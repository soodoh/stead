//! What moves in the conversation while a Turn runs, and what it costs to draw: text that streams
//! in, the output of commands, spinners and timers.

mod common;

use std::cell::Cell;
use std::io::{self, Write};
use std::rc::Rc;

use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{KeyCode, MouseEventKind};
use ratatui::layout::{Position, Rect, Size};
use ratatui::style::{Color, Modifier};
use ratatui::{Terminal, TerminalOptions, Viewport};
use serde_json::{Value, json};
use stead_protocol::Ulid;

use common::app_driver::{
    AppDriver, HeadlessApp, SIZES, SteadTui, after_now, assert_app_snapshots,
};
use common::fake_steady::FakeSteady;
use common::open_thread::*;

/// The id of an item that was created this many milliseconds after the clock starts.
fn id(millis: i64, nth: u128) -> String {
    let created = after_now(millis).unix_millis().unsigned_abs();
    Ulid::from_u128(u128::from(created) << 80 | nth).to_string()
}

/// A Turn that starts with the clock, in a conversation without the sidebar.
fn open_turn(steady: &FakeSteady, log: &mut Log<'_>) -> AppDriver<SteadTui> {
    let start = id(0, 1);
    log.append([
        user("m1", "Fix the build"),
        create(&start, json!({ "type": "turn_started" })),
        set_turn("m1"),
    ]);
    let mut driver = open(steady);
    driver.key(TOGGLE_SIDEBAR);
    driver.tick_at(0);
    driver
}

/// Lets time pass until `to` as `stead` does it, with each tick when it is due.
fn pass(driver: &mut AppDriver<SteadTui>, from: i64, to: i64) {
    let mut at = from;
    while at < to {
        at = to.min(at + tick_after(driver));
        driver.tick_at(at);
    }
}

fn tick_after(driver: &AppDriver<SteadTui>) -> i64 {
    driver.tick_after().as_millis().try_into().unwrap()
}

fn is_redrawn(driver: &mut AppDriver<SteadTui>) -> bool {
    let mut drawn = false;
    driver.draw_changes(|_| drawn = true);
    drawn
}

/// Lets time pass until `to`, and asserts that it is drawn whenever the screen is another, and only
/// then. What shows at the start has been drawn.
#[track_caller]
fn assert_draws_only_changes(driver: &mut AppDriver<SteadTui>, from: i64, to: i64) {
    is_redrawn(driver);
    let mut drawn = driver.screen();
    let mut at = from;
    while at < to {
        at = to.min(at + tick_after(driver));
        driver.tick_at(at);
        let screen = driver.screen();
        assert_eq!(is_redrawn(driver), screen != drawn, "{at}\n{screen}");
        drawn = screen;
    }
}

/// The colours and weights of `text` on the screen.
fn looks(driver: &AppDriver<SteadTui>, text: &str) -> Vec<(Color, Modifier)> {
    let at = find(driver, text);
    let buffer = driver.buffer();
    let columns = 0..u16::try_from(text.chars().count()).unwrap();
    let cells = columns.map(|column| &buffer[Position::new(at.x + column, at.y)]);
    cells.map(|cell| (cell.fg, cell.modifier)).collect()
}

fn lines(count: usize) -> String {
    let lines = (1..=count).map(|line| format!("line {line:02}\n"));
    lines.collect()
}

#[test]
fn full_motion_has_a_spinner_a_timer_and_a_shimmer() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    log.stream(&mut driver, [tool("t1", "cargo test", "in_progress")]);
    assert_shows(&driver, "⠋ $ cargo test");
    assert_shows(&driver, "⠋ Working · 0s");
    driver.tick_at(100);
    assert_shows(&driver, "⠙ $ cargo test");
    assert_shows(&driver, "⠙ Working · 0s");
    driver.tick_at(1000);
    assert_shows(&driver, "Working · 1s");

    // A band of the terminal's own foreground moves over dark grey, and there is nothing else.
    let mut seen = Vec::new();
    for at in (1000..3000).step_by(66) {
        driver.tick_at(at);
        for text in ["Working", "$ cargo test"] {
            let looks = looks(&driver, text);
            for (color, _) in &looks {
                assert!(matches!(color, Color::Reset | Color::DarkGray), "{color}");
            }
            seen.push(looks);
        }
    }
    seen.sort_by_key(|looks| format!("{looks:?}"));
    seen.dedup();
    assert!(seen.len() > 20, "{}", seen.len());
}

#[test]
fn reduced_motion_has_a_slow_spinner_and_no_shimmer() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    driver.save_config("conversation.motion = 'reduced'");
    for (at, footer) in [
        (400, "⠋ Working · 0s"),
        (500, "⠹ Working · 0s"),
        (900, "⠹ Working · 0s"),
        (1000, "⠴ Working · 1s"),
    ] {
        driver.tick_at(at);
        assert_shows(&driver, footer);
        assert_eq!(
            looks(&driver, "Working"),
            [(Color::Reset, Modifier::empty()); 7]
        );
    }
}

#[test]
fn without_motion_only_the_timer_moves() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    driver.save_config("conversation.motion = 'off'");
    let reply = "Every word of this is there as soon as it has arrived. ".repeat(4);
    let bodies = [
        tool("t1", "cargo test", "in_progress"),
        text("a1", "assistant_message", ""),
        append_text("a1", &reply),
    ];
    log.stream(&mut driver, bodies);
    assert_eq!(driver.screen().matches("arrived.").count(), 4);
    let before = driver.screen();
    pass(&mut driver, 0, 5000);
    assert_shows(&driver, "● Working · 5s");
    let after = driver.screen().replace("Working · 5s", "Working · 0s");
    assert_eq!(after, before);
}

#[test]
fn without_motion_a_reply_is_whole_as_soon_as_it_is_complete() {
    for reply in ["Done.", "It is done."] {
        let steady = FakeSteady::new();
        let mut log = Log::new(&steady);
        let mut driver = open_turn(&steady, &mut log);
        driver.save_config("conversation.motion = 'off'");
        let bodies = [
            text("a1", "assistant_message", ""),
            append_text("a1", reply),
            set_status("a1", "completed"),
            completed("f1"),
        ];
        log.stream(&mut driver, bodies);
        assert_shows(&driver, reply);
        assert_draws_only_changes(&mut driver, 0, 2000);
    }
}

#[test]
fn turning_motion_off_shows_what_was_still_to_come() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    let bodies = [
        text("a1", "assistant_message", ""),
        append_text("a1", "It is done."),
        set_status("a1", "completed"),
        completed("f1"),
    ];
    log.stream(&mut driver, bodies);
    assert_hides(&driver, "done.");
    driver.save_config("conversation.motion = 'off'");
    assert_shows(&driver, "It is done.");
}

#[test]
fn find_goes_to_what_is_still_to_come_of_a_thought() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    let thought = format!("{}The needle is here.", "Some hay. ".repeat(60));
    let bodies = [text("r1", "reasoning", ""), append_text("r1", &thought)];
    log.stream(&mut driver, bodies);
    driver.tick_at(33);
    assert_hides(&driver, "needle");
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "/needle");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "1 of 1");
    let look = (Color::Yellow, Modifier::REVERSED);
    let (color, modifier) = looks(&driver, "needle is")[0];
    assert_eq!((color, modifier & Modifier::REVERSED), look);
}

#[test]
fn what_is_still_to_come_of_a_thought_does_not_move_what_the_user_reads_back() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    driver.save_config("conversation.thinking = 'show'");
    let numbers: Vec<String> = (1..=60).map(|line| format!("line {line}.")).collect();
    let bodies = [
        text("a1", "assistant_message", &numbers.join("  \n")),
        text("r1", "reasoning", ""),
        append_text("r1", &"Some hay. ".repeat(60)),
    ];
    log.stream(&mut driver, bodies);
    driver.tick_at(33);
    let row = |driver: &AppDriver<SteadTui>| find(driver, "line 50.").y;
    let before = row(&driver);
    driver.mouse(wheel(MouseEventKind::ScrollUp));
    assert_eq!(row(&driver), before + 3);
}

#[test]
fn text_that_arrives_at_once_shows_bit_by_bit() {
    for motion in ["full", "reduced"] {
        let steady = FakeSteady::new();
        let mut log = Log::new(&steady);
        let mut driver = open_turn(&steady, &mut log);
        driver.save_config(&format!("conversation.motion = '{motion}'"));
        let words = |numbers: std::ops::RangeInclusive<usize>| -> String {
            numbers.map(|word| format!("w{word:03} ")).collect()
        };
        let shown = |driver: &AppDriver<SteadTui>| {
            let screen = driver.screen();
            ["w0", "w1", "w2"]
                .map(|word| screen.matches(word).count())
                .iter()
                .sum::<usize>()
        };
        let bodies = [
            text("a1", "assistant_message", ""),
            append_text("a1", &words(1..=100)),
        ];
        log.stream(&mut driver, bodies);
        let mut counts = vec![shown(&driver)];
        for step in 0..40 {
            pass(&mut driver, step * 66, (step + 1) * 66);
            counts.push(shown(&driver));
        }
        assert_eq!(counts[0], 0);
        let steps = counts.windows(2).map(|counts| counts[1] - counts[0]);
        assert!(steps.max().unwrap() <= 15, "{counts:?}");
        assert_eq!(*counts.last().unwrap(), 100, "{counts:?}");

        // What is left at the end is soon there.
        let bodies = [
            append_text("a1", &words(101..=200)),
            set_status("a1", "completed"),
            completed("f1"),
        ];
        log.stream(&mut driver, bodies);
        assert!(shown(&driver) < 110);
        pass(&mut driver, 2640, 3300);
        assert_eq!(shown(&driver), 200);
    }
}

#[test]
fn text_that_streams_in_does_not_move_what_the_user_reads_back() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    let lines: Vec<String> = (1..=60).map(|line| format!("line {line}.")).collect();
    let bodies = [text("a1", "assistant_message", &lines.join("  \n"))];
    log.stream(&mut driver, bodies);
    driver.save_config("conversation.motion = 'reduced'");
    driver.mouse(wheel(MouseEventKind::ScrollUp));
    let top = |driver: &AppDriver<SteadTui>| -> Vec<String> {
        driver
            .screen()
            .lines()
            .take(30)
            .map(str::to_owned)
            .collect()
    };
    let before = top(&driver);
    let more = "More of it. ".repeat(100);
    log.stream(&mut driver, [append_text("a1", &format!("  \n{more}"))]);
    for step in 0..40 {
        driver.tick_at(step * 66);
        assert_eq!(top(&driver), before, "{step}");
    }
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "G");
    assert_shows(&driver, "More of it.");
}

/// A reply with some of all that streams in, up to a table's row that isn't complete.
const REPLY: &str = "\
## What changed

Archiving is now **ordered**: the holder exits, *then* the worktree goes.

| Approach | Race left | Extra time | Where I tried it | Notes |
| --- | --- | --- | --- | --- |
| Wait for exit | none | up to 5s | here and in CI | Needs the exit event, which we already have |
| Sweep afterwards | short | none | no | Leaves the directory visible until the next sweep |
| Lock the dir";

#[test]
fn markdown_shows_as_it_will_look_while_it_streams_in() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    let bodies = [
        text("a1", "assistant_message", ""),
        append_text("a1", REPLY),
    ];
    log.stream(&mut driver, bodies);
    pass(&mut driver, 0, 4000);
    assert_hides(&driver, "Lock");
    assert_app_snapshots!(driver, "streaming_table");

    let more =
        "ectory | none | none | yes | It deadlocked |\n\nRun `mise run check` and **see wheth";
    log.stream(&mut driver, [append_text("a1", more)]);
    pass(&mut driver, 4000, 5400);
    driver.resize(SIZES[0]);
    assert_shows(&driver, "Lock the directory");
    assert_shows(&driver, "Run mise run check and see  ");
    let bold = (Color::Reset, Modifier::BOLD);
    assert_eq!(looks(&driver, "see"), [bold; 3]);
    // Once it has been quiet for a moment, so does the word that isn't complete.
    pass(&mut driver, 5400, 6000);
    assert_shows(&driver, "Run mise run check and see wheth");
    // It is still there when more of it comes.
    log.stream(&mut driver, [append_text("a1", "er")]);
    driver.tick_at(6010);
    assert_shows(&driver, "and see wheth");
    log.stream(&mut driver, [append_text("a1", "**\n\n- ")]);
    pass(&mut driver, 6010, 7000);
    assert_hides(&driver, "•");
    log.stream(
        &mut driver,
        [
            append_text("a1", "it passes "),
            set_status("a1", "completed"),
        ],
    );
    pass(&mut driver, 7000, 8000);
    assert_shows(&driver, "• it passes");
}

/// The rows of a command's output under it.
fn output_rows(driver: &AppDriver<SteadTui>) -> Vec<String> {
    let screen = driver.screen();
    let rows = screen.lines().filter_map(|row| row.split_once("  │ "));
    let rows = rows.map(|(_, row)| row.trim_end_matches(['"', ' ']).to_owned());
    rows.filter(|row| row.contains("line")).collect()
}

#[test]
fn a_running_commands_last_lines_show_under_it() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    let bodies = [
        tool("t1", "cargo test", "in_progress"),
        append_output("t1", &lines(9)),
    ];
    log.stream(&mut driver, bodies);
    let expected = [
        "… 4 earlier lines",
        "line 05",
        "line 06",
        "line 07",
        "line 08",
        "line 09",
    ];
    assert_eq!(output_rows(&driver), expected);
    // Of a conversation of 14 rows, that is about a quarter.
    driver.resize(SIZES[2]);
    let expected = ["… 6 earlier lines", "line 07", "line 08", "line 09"];
    assert_eq!(output_rows(&driver), expected);
    driver.resize(Size::new(60, 13));
    assert_eq!(output_rows(&driver).len(), 3);
}

#[test]
fn a_finished_commands_output_stays_for_a_moment() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    let bodies = [
        tool("t1", "cargo test", "in_progress"),
        append_output("t1", &lines(3)),
    ];
    log.stream(&mut driver, bodies);
    driver.tick_at(1000);
    log.stream(&mut driver, [set_status("t1", "completed")]);
    pass(&mut driver, 1000, 1690);
    assert_shows(&driver, "✓ $ cargo test");
    assert_eq!(output_rows(&driver).len(), 3);
    driver.tick_at(1700);
    assert_shows(&driver, "Ran 1 command ›");
    assert_eq!(output_rows(&driver).len(), 0);

    // It goes with the rest once the Turn is over.
    let bodies = [
        tool("t2", "cargo clippy", "in_progress"),
        append_output("t2", &lines(3)),
        set_status("t2", "completed"),
        completed("f1"),
    ];
    log.stream(&mut driver, bodies);
    assert_eq!(output_rows(&driver).len(), 0);
    assert_shows(&driver, "Worked");
}

/// Whether there is a box as wide as the conversation.
fn has_box(driver: &AppDriver<SteadTui>) -> bool {
    driver.screen().contains("\" ╰──")
}

#[test]
fn a_box_has_the_output_from_the_first_command_until_the_turn_ends() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    driver.save_config("conversation.output = 'panel'");
    let read = json!({ "file_path": "src/lib.rs" });
    let read = call("r1", ("Read", "read"), "src/lib.rs", read, "completed");
    log.stream(&mut driver, [read]);
    assert!(!has_box(&driver));

    let test = id(2000, 2);
    driver.tick_at(2000);
    let bodies = [
        tool(&test, "cargo test --workspace", "in_progress"),
        append_output(&test, &lines(9)),
    ];
    log.stream(&mut driver, bodies);
    driver.tick_at(5000);
    assert_eq!(output_rows(&driver).len(), 0);
    // It has five lines, and where the window is low about a quarter of the conversation's.
    assert_app_snapshots!(driver, "output_panel");

    // It stays when the command ends, with the time that it took.
    log.stream(&mut driver, [set_status(&test, "completed")]);
    driver.tick_at(9000);
    assert_shows(&driver, "✓ $ cargo test --workspace");
    assert_shows(&driver, "line 09");
    // The next command takes its place, whose output is still to come.
    log.stream(&mut driver, [tool("t2", "cargo clippy", "in_progress")]);
    assert_hides(&driver, "line 09");
    assert_shows(&driver, "$ cargo clippy ");
    assert!(has_box(&driver));
    log.stream(
        &mut driver,
        [set_status("t2", "completed"), completed("f1")],
    );
    assert!(!has_box(&driver));
}

#[test]
fn plus_and_minus_change_how_many_lines_of_output_show() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    let bodies = [
        tool("t1", "cargo test", "in_progress"),
        append_output("t1", &lines(9)),
    ];
    log.stream(&mut driver, bodies);
    // In the composer they are text.
    type_text(&mut driver, "+-");
    assert_shows(&driver, "› +-");
    driver.save_config("# mine\n[diff]\nlayout = 'split'\n");

    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "+");
    assert_shows(&driver, "6 lines of output");
    assert_eq!(output_rows(&driver)[1], "line 04");
    let saved = driver.saved_config();
    assert!(
        saved.starts_with("# mine\n[diff]\nlayout = 'split'\n"),
        "{saved}"
    );
    assert!(
        saved.contains("[conversation]\noutput_lines = 6\n"),
        "{saved}"
    );

    type_text(&mut driver, "-----");
    assert_shows(&driver, "1 line of output");
    // None at all is for another setting to say.
    type_text(&mut driver, "-");
    assert_shows(&driver, "1 line of output");
    assert_eq!(output_rows(&driver)[1..], ["line 09"]);

    // More than a key sets stays as it is.
    driver.save_config("conversation.output_lines = 80");
    type_text(&mut driver, "+");
    assert_shows(&driver, "80 lines of output");
    type_text(&mut driver, "-");
    assert_shows(&driver, "79 lines of output");
}

#[test]
fn a_config_that_is_refused_stays_as_it_is() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    let bodies = [
        tool("t1", "cargo test", "in_progress"),
        append_output("t1", &lines(9)),
    ];
    log.stream(&mut driver, bodies);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    driver.save_config("conversation.motion = 'wild'");
    type_text(&mut driver, "+");
    assert_shows(&driver, "config.toml wasn't changed");
    assert_eq!(output_rows(&driver).len(), 1 + 5);
    assert_eq!(driver.saved_config(), "conversation.motion = 'wild'");
}

#[test]
fn a_retried_overload_folds_with_the_work() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    let overloaded = "Claude is overloaded · retrying in 2s";
    let bodies = [
        tool("t1", "cargo test", "completed"),
        notice("n1", "warning", overloaded),
    ];
    log.stream(&mut driver, bodies);
    assert_app_snapshots!(driver, "overloaded");
    let bodies = [
        text("a1", "assistant_message", "It builds again."),
        create(
            &id(6000, 3),
            json!({ "type": "turn_finished", "outcome": { "type": "completed" } }),
        ),
    ];
    log.stream(&mut driver, bodies);
    assert_hides(&driver, "overloaded");
    click_on(&mut driver, "Worked for 6s ›");
    assert_shows(&driver, overloaded);
}

#[test]
fn an_idle_conversation_draws_nothing() {
    for motion in ["full", "reduced", "off"] {
        let steady = FakeSteady::new();
        let mut log = Log::new(&steady);
        let mut driver = open_turn(&steady, &mut log);
        driver.save_config(&format!("conversation.motion = '{motion}'"));
        assert!(is_redrawn(&mut driver));
        driver.tick_at(tick_after(&driver));
        assert!(
            is_redrawn(&mut driver),
            "a Turn runs with motion = {motion}"
        );
        // What a Harness left running is over all the same.
        let bodies = [
            tool("t1", "cargo test", "in_progress"),
            text("a1", "assistant_message", "Done."),
            completed("f1"),
        ];
        log.stream(&mut driver, bodies);
        assert!(is_redrawn(&mut driver));
        // The head of the log is marked as read meanwhile.
        for tick in 1..100 {
            driver.tick_at(1000 + tick * 100);
            assert!(!is_redrawn(&mut driver), "{motion}, tick {tick}");
        }
        driver.key(KeyCode::Esc);
        assert!(is_redrawn(&mut driver));
    }
}

#[test]
fn a_command_that_ends_with_the_turn_leaves_nothing_moving() {
    for settings in [
        "",
        "conversation.output = 'panel'",
        "conversation.output = 'hide'",
        "conversation.tools = 'hide'",
        "conversation.finished = 'open'",
    ] {
        let steady = FakeSteady::new();
        let mut log = Log::new(&steady);
        let mut driver = open_turn(&steady, &mut log);
        driver.save_config(&format!("{settings}\n"));
        let bodies = [
            tool("t1", "cargo test", "in_progress"),
            append_output("t1", &lines(3)),
            set_status("t1", "completed"),
            completed("f1"),
        ];
        log.stream(&mut driver, bodies);
        assert_draws_only_changes(&mut driver, 0, 2000);
    }
}

/// An entry that is something the Subagent `s1` did.
fn in_subagent(mut body: Value) -> Value {
    body["item"]["scope"] = "s1".into();
    body
}

fn subagent(id: &str) -> Value {
    let kind = json!({
        "type": "subagent_started", "subagent_id": "s1", "description": "Look around",
        "harness_ids": [], "status": "in_progress",
    });
    create(id, kind)
}

#[test]
fn what_a_folded_subagent_writes_does_not_move() {
    for motion in ["full", "reduced", "off"] {
        let steady = FakeSteady::new();
        let mut log = Log::new(&steady);
        let mut driver = open_turn(&steady, &mut log);
        driver.save_config(&format!("conversation.motion = '{motion}'"));
        let bodies = [
            subagent("s"),
            text("a1", "assistant_message", "It is looking."),
            completed("f1"),
            in_subagent(text("a2", "assistant_message", "")),
            in_subagent(text("p1", "plan", "Look")),
        ];
        log.stream(&mut driver, bodies);
        assert_hides(&driver, "Look around");
        is_redrawn(&mut driver);
        let plan =
            json!({ "type": "set_plan", "text": "Look at all of it, and then again. ".repeat(9) });
        let bodies = [
            append_text("a2", &"I have looked at a part of it. ".repeat(9)),
            patch("p1", plan),
        ];
        log.stream(&mut driver, bodies);
        assert!(!is_redrawn(&mut driver));
        assert_draws_only_changes(&mut driver, 0, 3000);

        // Once the Subagent has ended, so has what it wrote.
        log.stream(&mut driver, [set_status("s", "completed")]);
        click_on(&mut driver, "Worked");
        click_on(&mut driver, "Look around");
        assert_shows(&driver, "a part of it.");
        assert_draws_only_changes(&mut driver, 3000, 5000);
    }
}

#[test]
fn a_running_subagent_that_is_scrolled_away_does_not_move() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    driver.save_config("conversation.finished = 'open'");
    let numbers: Vec<String> = (1..=60).map(|line| format!("line {line}.")).collect();
    let bodies = [
        subagent("s"),
        text("a1", "assistant_message", &numbers.join("  \n")),
        completed("f1"),
    ];
    log.stream(&mut driver, bodies);
    assert_hides(&driver, "Look around");
    assert_draws_only_changes(&mut driver, 0, 1000);
}

#[test]
fn output_that_was_to_go_is_gone_when_the_user_leaves_a_subagent() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    let bodies = [
        subagent("s"),
        in_subagent(text("a2", "assistant_message", "I looked.")),
        set_status("s", "completed"),
        tool("t1", "cargo test", "in_progress"),
        append_output("t1", &lines(3)),
    ];
    log.stream(&mut driver, bodies);
    log.stream(&mut driver, [set_status("t1", "completed")]);
    assert_eq!(output_rows(&driver).len(), 3);
    click_on(&mut driver, "Look around");
    pass(&mut driver, 0, 1000);
    type_text(&mut driver, "h");
    assert_shows(&driver, "Ran 1 command");
    assert_eq!(output_rows(&driver).len(), 0);
}

#[test]
fn a_subagent_that_goes_on_after_the_turn_moves_while_it_shows() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    let subagent = id(0, 4);
    let started = json!({
        "type": "subagent_started", "subagent_id": "s1", "description": "Look around",
        "harness_ids": [], "status": "in_progress",
    });
    let bodies = [
        create(&subagent, started),
        text("a1", "assistant_message", "It is looking."),
        completed("f1"),
    ];
    log.stream(&mut driver, bodies);
    assert_hides(&driver, "Look around");
    is_redrawn(&mut driver);
    driver.tick_at(66);
    assert!(!is_redrawn(&mut driver));

    click_on(&mut driver, "Worked");
    is_redrawn(&mut driver);
    driver.tick_at(180);
    assert_shows(&driver, "⠹ Look around");
    assert!(is_redrawn(&mut driver));
    log.stream(&mut driver, [set_status(&subagent, "completed")]);
    is_redrawn(&mut driver);
    driver.tick_at(300);
    assert!(!is_redrawn(&mut driver));
}

#[test]
fn the_cursor_on_the_last_block_goes_back_to_the_end() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    let replies = (0..12).map(|at| {
        text(
            &format!("a{at}"),
            "assistant_message",
            "One\n\nTwo\n\nThree",
        )
    });
    log.stream(&mut driver, replies);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "kkkkkkkkkkkk");
    assert_hides(&driver, "Working");
    type_text(&mut driver, "jjjjjjjjjjjj");
    assert_shows(&driver, "Working");
}

/// Counts what is written to it.
#[derive(Clone, Default)]
struct Written(Rc<Cell<usize>>);

impl Write for Written {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.set(self.0.get() + bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// When what of a Turn of 53 seconds arrives: thoughts, messages, calls and a Subagent.
fn script() -> Vec<(i64, Value)> {
    let mut script = Vec::new();
    // As a Harness sends it, in uneven pieces.
    let stream = |script: &mut Vec<_>, kind, from: i64, item: u128, all: &str| {
        let item = id(from, item);
        script.push((from, text(&item, kind, "")));
        let (mut rest, mut at) = (all, from);
        for size in [3, 40, 11, 60, 5, 24].into_iter().cycle() {
            let (piece, after) = rest.split_at(rest.floor_char_boundary(size));
            at += 250;
            script.push((at, append_text(&item, piece)));
            rest = after;
            if rest.is_empty() {
                break;
            }
        }
        script.push((at, set_status(&item, "completed")));
    };
    let run = |script: &mut Vec<_>, item: u128, (from, to): (i64, i64), what: &str, status| {
        let item = id(from, item);
        script.push((from, tool(&item, what, "in_progress")));
        for (line, at) in (from + 300..to).step_by(300).enumerate() {
            let output =
                format!("        PASS [   0.0{line:02}s] stead-daemon worktree::case_{line}\n");
            script.push((at, append_output(&item, &output)));
        }
        script.push((to, set_status(&item, status)));
    };
    let think = "The directory goes while the holder still writes to it, so the archive has to \
                 wait for the holder to exit. Let me read how it says that it has.";
    stream(&mut script, "reasoning", 0, 10, think);
    let plan = "I'll reproduce it with a test first, then wait for the holder to exit before the \
                worktree is removed.";
    stream(&mut script, "assistant_message", 5000, 11, plan);
    run(
        &mut script,
        12,
        (8000, 16_000),
        "cargo nextest run -p stead-daemon worktree",
        "failed",
    );
    let subagent = id(17_000, 13);
    let started = json!({
        "type": "subagent_started", "subagent_id": "s1", "description": "Check other callers",
        "harness_ids": [], "status": "in_progress",
    });
    script.push((17_000, create(&subagent, started)));
    let retry = "Claude is overloaded · retrying in 2s";
    script.push((20_000, notice(&id(20_000, 14), "warning", retry)));
    run(
        &mut script,
        15,
        (22_000, 34_000),
        "cargo nextest run --workspace",
        "completed",
    );
    script.push((35_000, set_status(&subagent, "completed")));
    let reply = format!(
        "{REPLY}ectory | none | none | yes | It deadlocked |\n\n```rust\nif let Some(holder) = live.get(&id) {{\n    holder.wait_for_exit(EXIT_GRACE).await?;\n}}\n```\n\nAll tests pass."
    );
    stream(&mut script, "assistant_message", 36_000, 16, &reply);
    script.push((53_000, completed(&id(53_000, 17))));
    script.sort_by_key(|(at, _)| *at);
    script
}

/// How many bytes a second `stead` writes to a terminal of 120×40 during [`script`].
fn cost_of_a_turn(motion: &str) -> usize {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_turn(&steady, &mut log);
    driver.save_config(&format!("conversation.motion = '{motion}'"));
    let written = Written::default();
    let viewport = Viewport::Fixed(Rect::new(0, 0, SIZES[0].width, SIZES[0].height));
    let backend = CrosstermBackend::new(written.clone());
    let mut terminal = Terminal::with_options(backend, TerminalOptions { viewport }).unwrap();
    let mut draw = |driver: &mut AppDriver<SteadTui>| {
        driver.draw_changes(|app| {
            terminal.draw(|frame| app.render(frame)).unwrap();
        });
    };
    draw(&mut driver);
    written.0.set(0);

    let mut script = script().into_iter().peekable();
    let mut tick = 0;
    while script.peek().is_some() {
        tick += tick_after(&driver);
        while let Some((at, body)) = script.next_if(|(at, _)| *at < tick) {
            // What arrives together is drawn together.
            let mut bodies = vec![body];
            while let Some((_, body)) = script.next_if(|(next, _)| *next == at) {
                bodies.push(body);
            }
            log.stream(&mut driver, bodies);
            draw(&mut driver);
        }
        driver.tick_at(tick);
        draw(&mut driver);
    }
    written.0.get() / 53
}

/// The prototype wrote 5.5 kB/s with `full` and 2.9 kB/s with `off` for a Turn like this one. The
/// script and the clock are always the same, so if this fails, a change made drawing dearer. Raise
/// a limit only for something that is worth it over a slow connection.
#[test]
fn a_turn_costs_no_more_to_draw_than_it_did() {
    let costs = std::thread::scope(|scope| {
        let runs = ["full", "reduced", "off"].map(|motion| scope.spawn(|| cost_of_a_turn(motion)));
        runs.map(|run| run.join().unwrap())
    });
    let [full, reduced, off] = costs;
    assert!(full < 2400 && reduced < 770 && off < 610, "{costs:?}");
}
