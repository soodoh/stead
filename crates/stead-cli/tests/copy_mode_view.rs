//! Seam 1 of copy mode, against the scripted fake Steady: what it shows over a Terminal and over the
//! conversation, and what it puts on the clipboard.

mod common;

use std::process::Command;

use common::Scratch;
use common::app_driver::{AppDriver, SIZES, SteadTui};
use common::fake_steady::FakeSteady;
use common::open_thread::{
    self, Log, TOGGLE_SIDEBAR, append_output, append_text, assert_hides, assert_shows, completed,
    control, find, set_turn, started, text, tool, type_text, user, wheel,
};
use common::pty::Pty;
use common::terminal_pane::*;
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::crossterm::event::{KeyCode, MouseEventKind};
use ratatui::layout::{Position, Size};
use ratatui::style::{Color, Modifier};
use stead_cli::build;
use stead_client::ClientEvent;
use stead_protocol::terminal::TerminalEndReason;

type Driver = AppDriver<SteadTui>;

/// `stead` with the Thread open, and the Pane attached and focused.
fn in_pane(steady: &FakeSteady) -> Driver {
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.tick();
    driver.wait_for(|event| matches!(event, ClientEvent::TerminalAttached { .. }));
    // Over the conversation and the sidebar.
    driver.key(KeyCode::Esc);
    for _ in 0..2 {
        driver.key(control('w'));
        driver.key(KeyCode::Char('w'));
    }
    driver
}

fn copy_mode(driver: &mut Driver) {
    driver.key(control(' '));
    driver.key(KeyCode::Char('['));
}

/// What is on the screen in reverse video, from its top: what is selected in the default colour, and
/// what is found in yellow.
fn reversed(driver: &Driver, color: Color) -> Vec<String> {
    let buffer = driver.buffer();
    let rows = buffer.content.chunks(buffer.area.width.into());
    // The bottom bar has some of its own.
    let rows = rows.take(usize::from(buffer.area.height) - 1).skip(2);
    let texts = rows.map(|row| {
        let cells = row
            .iter()
            .filter(|cell| cell.modifier.contains(Modifier::REVERSED) && cell.fg == color);
        cells.map(|cell| cell.symbol()).collect::<String>()
    });
    texts.filter(|text| !text.is_empty()).collect()
}

/// The screen without word of a copy, which stays until the next key.
fn without_notice(driver: &Driver) -> String {
    driver.screen().replace("Copied", "      ")
}

/// Asserts the screen under this name and the current size.
fn assert_screen(driver: &Driver, name: &str, size: Size) {
    let suffix = format!("{}x{}", size.width, size.height);
    insta::with_settings!({ snapshot_suffix => suffix, omit_expression => true }, {
        insta::assert_snapshot!(name, driver.screen());
    });
}

/// What a shell has printed: thirty lines of a build, and the marks of fish 4 around it.
fn session() -> String {
    let compiled = (1..=30).map(|at| {
        let what = if at % 10 == 0 {
            "\x1b[31merror\x1b[0m in"
        } else {
            "Compiling"
        };
        format!("{what} crate-{at:02} v0.0.0\r\n")
    });
    let compiled: String = compiled.collect();
    format!(
        "\x1b]133;A\x07$ \x1b]133;B\x07cargo build\r\n\x1b]133;C\x07{compiled}\x1b]133;D;1\x07\
         \x1b]133;A\x07$ \x1b]133;B\x07"
    )
}

#[test]
fn copy_mode_on_a_terminal_searches_selects_and_copies() {
    let steady = a_steady("");
    let mut driver = in_pane(&steady);
    for (nth, size) in SIZES.into_iter().enumerate() {
        driver.resize(size);
        resync(&steady, &mut driver, view_size(size), "");
        write(&steady, &mut driver, &session());
        let before = without_notice(&driver);
        copy_mode(&mut driver);
        assert_screen(&driver, "terminal", size);
        type_text(&mut driver, "?ERROR");
        assert_shows(&driver, "copy mode · ?ERROR█  no matches");
        driver.key(control('u'));
        type_text(&mut driver, "error");
        driver.key(KeyCode::Enter);
        type_text(&mut driver, "nVj");
        assert_screen(&driver, "terminal_selected", size);
        assert_shows(&driver, "copy mode · ?error  3 matches");
        assert_eq!(
            reversed(&driver, Color::Reset),
            ["error in crate-20 v0.0.0", "Compiling crate-21 v0.0.0"]
        );
        driver.key(KeyCode::Char('y'));
        assert_eq!(driver.copied().len(), nth + 1);
        assert_eq!(
            driver.copied()[nth],
            "error in crate-20 v0.0.0\nCompiling crate-21 v0.0.0"
        );
        assert_shows(&driver, "Copied");
        // The Terminal is back as it was, with the keys.
        assert_eq!(without_notice(&driver), before);
    }
    assert_eq!(steady.terminal_inputs(), []);
}

#[test]
fn copy_mode_stands_out_with_its_cursor_and_what_it_found() {
    let steady = a_steady("one two\r\ntwo three\r\n$ ");
    let mut driver = in_pane(&steady);
    copy_mode(&mut driver);
    let (at, style) = driver.cursor().unwrap();
    assert_eq!(style, SetCursorStyle::SteadyBlock);
    let prompt = find(&driver, "$ ");
    assert_eq!(at, prompt);
    type_text(&mut driver, "gg/two");
    assert_eq!(reversed(&driver, Color::Yellow), ["two", "two"]);
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "copy mode · /two  1 of 2");
    let mut first = find(&driver, "one two");
    first.x += 4;
    assert_eq!(driver.cursor().unwrap().0, first);
    let first = driver.buffer()[first].modifier;
    assert!(first.contains(Modifier::BOLD | Modifier::UNDERLINED));

    // Under a popup, the cursor and the keys are the popup's.
    driver.key(KeyCode::F(1));
    assert_eq!(driver.cursor(), None);
    assert_shows(&driver, "Copy the last command's output and leave");
    driver.key(KeyCode::Esc);
    assert_shows(&driver, "1 of 2");

    driver.key(KeyCode::Char('q'));
    assert_hides(&driver, "copy mode");
    assert_eq!(reversed(&driver, Color::Yellow), Vec::<String>::new());
    let (at, _) = driver.cursor().unwrap();
    assert_eq!(at, Position::new(prompt.x + 2, prompt.y));
}

#[test]
fn a_long_query_leaves_room_for_the_count() {
    let long = "a very long line of output that has a great many words in it";
    let steady = a_steady(long);
    let mut driver = in_pane(&steady);
    driver.resize(SIZES[2]);
    copy_mode(&mut driver);
    driver.key(KeyCode::Char('/'));
    driver.paste(long);
    assert_shows(&driver, "a great many words in it█  1 match ");
}

#[test]
fn both_keys_start_it_in_both_presets_and_q_and_escape_leave() {
    let steady = a_steady("$ ");
    let mut driver = in_pane(&steady);
    for (preset, prefix) in [("vim", ' '), ("emacs", 'z')] {
        driver.save_config(&format!("[keys]\npreset = \"{preset}\"\n"));
        for (start, leave) in [
            (KeyCode::Char('['), KeyCode::Char('q')),
            (KeyCode::Enter, KeyCode::Esc),
        ] {
            driver.key(control(prefix));
            driver.key(start);
            assert_shows(&driver, "copy mode");
            driver.key(leave);
            assert_hides(&driver, "copy mode");
        }
    }
    assert_eq!(steady.terminal_inputs(), [], "the program gets none of it");
}

#[test]
fn what_a_terminal_does_meanwhile_shows_once_copy_mode_is_left() {
    let steady = a_steady("$ ");
    let mut driver = in_pane(&steady);
    write(&steady, &mut driver, "make\r\n");
    copy_mode(&mut driver);
    type_text(&mut driver, "kv$");
    write(&steady, &mut driver, "\x1b[2J\x1b[Hdone");
    assert_shows(&driver, "$ make");
    // Neither does a new snapshot, or the end of the program, move anything.
    resync(&steady, &mut driver, size(86, 14), "restored");
    steady.end_terminal(&pane(), TerminalEndReason::Exited { code: 3 });
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexChange { .. }));
    assert_shows(&driver, "$ make");
    assert_shows(&driver, "Exit status 3");
    assert_hides(&driver, "restart");
    // Pasted text goes nowhere either.
    driver.paste("rm -rf .");
    driver.key(KeyCode::Enter);
    assert_eq!(driver.copied(), ["$ make"]);
    assert_shows(&driver, "restored");
    assert_eq!(steady.terminal_inputs(), []);
    // One that has ended can be copied from too.
    copy_mode(&mut driver);
    type_text(&mut driver, "Vy");
    assert_eq!(driver.copied()[1..], ["restored"]);
}

#[test]
fn y_copies_a_commands_output_whatever_programs_may_copy() {
    let steady = a_steady("");
    let mut driver = in_pane(&steady);
    driver.save_config("[terminal]\nosc52 = \"off\"\n");
    copy_mode(&mut driver);
    driver.key(KeyCode::Char('Y'));
    assert_shows(&driver, "No marked command here or further up");
    driver.key(KeyCode::Char('q'));
    write(&steady, &mut driver, &session());
    copy_mode(&mut driver);
    driver.key(KeyCode::Char('Y'));
    let [output] = &driver.copied()[..] else {
        panic!("it is copied once");
    };
    assert_eq!(output.lines().count(), 30);
    assert!(output.starts_with("Compiling crate-01"), "{output}");
    assert!(output.ends_with("error in crate-30 v0.0.0"), "{output}");
}

#[test]
fn copy_mode_ends_with_what_it_is_on() {
    let steady = a_steady("$ ");
    let mut driver = in_pane(&steady);
    copy_mode(&mut driver);
    show_pane(&steady, false);
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexChange { .. }));
    assert_hides(&driver, "copy mode");
    // The composer has the keys.
    type_text(&mut driver, "hj");
    assert_shows(&driver, "› hj");

    // On another page there is nothing to copy from.
    open_thread::click_on(&mut driver, "Needs you");
    copy_mode(&mut driver);
    assert_shows(&driver, "There is no conversation or Terminal here");
}

#[test]
fn a_terminal_that_is_being_attached_has_nothing_to_copy_yet() {
    let steady = a_steady("$ ");
    let mut driver = in_pane(&steady);
    driver.resize(SIZES[2]);
    // It is detached behind the conversation, and attached again.
    driver.key(control('\\'));
    driver.key(control('n'));
    driver.key(KeyCode::Esc);
    driver.key(control('w'));
    driver.key(KeyCode::Char('w'));
    driver.key(control('w'));
    driver.key(KeyCode::Char('w'));
    assert_shows(&driver, "Attaching…");
    copy_mode(&mut driver);
    assert_shows(&driver, "There is nothing");
    assert_hides(&driver, "copy mode");
}

const REPLY: &str = "The build failed because `crate-a` still asks for the old name of the \
                     feature, which was renamed last week in the workspace.\n\n\
                     - Rename the feature in the manifest of every crate that asks for it, and \
                     then build again\n- Done\n\n\
                     ```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\n\
                     See https://a.dev/docs for more.";

/// The Thread with a conversation, without the sidebar.
fn a_conversation<'a>(steady: &'a FakeSteady, log: &mut Log<'a>) -> Driver {
    log.append([
        user("m1", "Why is the build red?"),
        started(),
        set_turn("m1"),
        tool("t1", "cargo build", "completed"),
        text("a1", "assistant_message", REPLY),
        completed("end"),
    ]);
    let mut driver = open_thread::open(steady);
    driver.key(TOGGLE_SIDEBAR);
    driver.tick();
    driver
}

#[test]
fn copy_mode_on_the_conversation_searches_selects_and_copies() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = a_conversation(&steady, &mut log);
    type_text(&mut driver, "a draft");
    for size in SIZES {
        driver.resize(size);
        let before = without_notice(&driver);
        copy_mode(&mut driver);
        assert_screen(&driver, "conversation", size);
        type_text(&mut driver, "gg/feature");
        assert_shows(&driver, "copy mode · /feature█  2 matches");
        driver.key(KeyCode::Enter);
        // Down to the end of the first item of the list, which wraps.
        type_text(&mut driver, "n^v/again");
        driver.key(KeyCode::Enter);
        driver.key(KeyCode::Char('e'));
        assert_screen(&driver, "conversation_selected", size);
        driver.key(KeyCode::Char('y'));
        let item = "• Rename the feature in the manifest of every crate that asks for it, and \
                    then build again";
        assert_eq!(driver.copied().pop().unwrap(), item, "{size}");
        // The composer has the focus again, and its text.
        assert_eq!(without_notice(&driver), before);
    }
}

#[test]
fn a_long_query_leaves_room_for_the_count_while_steady_cant_be_reached() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = a_conversation(&steady, &mut log);
    driver.resize(SIZES[2]);
    driver.client_event(ClientEvent::Disconnected);
    copy_mode(&mut driver);
    driver.key(KeyCode::Char('/'));
    driver.paste("still asks for the old name of the feature, which was renamed last week");
    assert_shows(&driver, "reconnecting · copy mode · …");
    assert_shows(&driver, "was renamed last week█  1 match");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "reconnecting · copy mode · …");
    assert_shows(&driver, "was renamed last week  1 of 1");
}

#[test]
fn copies_of_the_conversation_have_what_it_says_without_its_frames() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = a_conversation(&steady, &mut log);
    driver.resize(SIZES[1]);
    let mut copy = |keys: &str| {
        copy_mode(&mut driver);
        for key in keys.chars() {
            driver.key(match key {
                '\n' => KeyCode::Enter,
                key => KeyCode::Char(key),
            });
        }
        driver.copied().pop().unwrap()
    };
    let code = "fn main() {\n    println!(\"hi\");\n}";
    assert_eq!(copy("gg/fn main\nVjjy"), code);
    assert_eq!(
        copy("gg/red\nVy"),
        "Why is the build red?",
        "a message in its box"
    );
    let paragraph = REPLY.lines().next().unwrap().replace('`', "");
    assert_eq!(copy("gg/The build\nV/workspace\ny"), paragraph);
    let whole = copy("ggVGy");
    let start = format!("Why is the build red?\n\nWorked ›\n\n{paragraph}\n\n•");
    assert!(whole.starts_with(&start), "the blank lines stay: {whole}");
    assert!(whole.contains(code), "{whole}");
    assert!(
        whole.contains("See https://a.dev/docs for more."),
        "{whole}"
    );
    assert!(!whole.contains(['│', '╭', '\x1b']), "{whole}");
}

#[test]
fn copies_of_a_wrapped_line_have_every_space_of_it() {
    let code = "let x = 1;                    // a long trailing comment";
    let command = "echo 'one two three                    four five six seven'";
    let output = "NAME                           STATUS     AGE of the thing";
    // Indented by more than a row, so that the first row is blank.
    let code_caret = format!("{}^ here", " ".repeat(60));
    let output_caret = format!("{}^ there", " ".repeat(60));
    // The wide space at its end gets a row of its own where the rest fills one.
    let full = "x".repeat(40);
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    log.append([
        started(),
        tool("t1", command, "completed"),
        append_output("t1", &format!("{output}\n{output_caret}\nDone")),
        text(
            "a1",
            "assistant_message",
            &format!("```rust\n{code}\n{code_caret}\n{full}\u{3000}\n}}\n```\n\nThe end."),
        ),
    ]);
    let mut driver = open_thread::open(&steady);
    driver.key(TOGGLE_SIDEBAR);
    driver.tick();
    // What find goes to shows in full: the command, and all of its output.
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "/STATUS");
    driver.key(KeyCode::Enter);
    // At each of these widths, the lines wrap somewhere else.
    for width in 24..=60 {
        driver.resize(Size::new(width, 30));
        copy_mode(&mut driver);
        type_text(&mut driver, "ggVGy");
        let copied = driver.copied().pop().unwrap();
        let code = format!("{code}\n{code_caret}\n{full}\n}}\n");
        let output = format!("{output}\n{output_caret}\nDone\n");
        for lines in [&code, command, &output] {
            assert!(copied.contains(lines), "{width}: {copied}");
        }
        // It is found as it is written, too.
        copy_mode(&mut driver);
        type_text(&mut driver, "gg/1;                    //");
        assert_shows(&driver, "1 match");
        // The first takes the search away, and the second leaves.
        driver.key(KeyCode::Esc);
        driver.key(KeyCode::Esc);
    }
}

#[test]
fn a_window_too_low_for_any_line_can_be_scrolled() {
    let turn = |driver: &mut Driver| {
        for height in (1..=14).rev() {
            driver.resize(Size::new(100, height));
            for kind in [MouseEventKind::ScrollDown, MouseEventKind::ScrollUp] {
                for _ in 0..3 {
                    driver.mouse(wheel(kind));
                }
            }
            driver.key(KeyCode::Char('G'));
            driver.mouse(wheel(MouseEventKind::ScrollDown));
            driver.screen();
        }
        driver.resize(SIZES[0]);
        assert_shows(driver, "copy mode");
    };
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = a_conversation(&steady, &mut log);
    copy_mode(&mut driver);
    turn(&mut driver);

    let steady = a_steady(&session());
    let mut driver = in_pane(&steady);
    steady.end_terminal(&pane(), TerminalEndReason::Exited { code: 0 });
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexChange { .. }));
    copy_mode(&mut driver);
    turn(&mut driver);
}

#[test]
fn the_conversation_stays_still_in_copy_mode() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = a_conversation(&steady, &mut log);
    driver.key(KeyCode::Esc);
    copy_mode(&mut driver);
    let before = driver.screen();
    log.stream(
        &mut driver,
        [
            user("m2", "And now?"),
            text("a2", "assistant_message", "It is"),
            append_text("a2", " green."),
        ],
    );
    driver.tick();
    assert_eq!(driver.screen(), before);
    // A link is still one.
    let link = (
        "https://a.dev/docs".to_owned(),
        "https://a.dev/docs".to_owned(),
    );
    assert_eq!(driver.links(), [link]);
    driver.key(KeyCode::Esc);
    assert_shows(&driver, "And now?");

    // The wheel scrolls copy mode, not what is behind it. A click there does nothing.
    driver.resize(SIZES[2]);
    let before = driver.screen();
    copy_mode(&mut driver);
    type_text(&mut driver, "gg");
    assert_shows(&driver, "Why is the build red?");
    for _ in 0..30 {
        driver.mouse(wheel(MouseEventKind::ScrollDown));
    }
    assert_hides(&driver, "Why is the build red?");
    open_thread::click_on(&mut driver, "https://a.dev/docs");
    assert_shows(&driver, "copy mode");
    driver.key(KeyCode::Esc);
    assert_eq!(driver.screen(), before);

    // Going elsewhere ends it.
    copy_mode(&mut driver);
    open_thread::click_on(&mut driver, "›");
    assert_hides(&driver, "copy mode");
    driver.key(KeyCode::Char('h'));
    assert_shows(&driver, "› h");
}

#[test]
fn what_copy_mode_hides_is_not_marked_as_read() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = a_conversation(&steady, &mut log);
    let marked = |steady: &FakeSteady| {
        let requests = steady.requests().into_iter();
        let bodies = requests.map(|request| serde_json::to_value(request.body).unwrap());
        bodies
            .filter(|body| body["type"] == "thread_mark_read")
            .count()
    };
    copy_mode(&mut driver);
    log.stream(&mut driver, [text("a2", "assistant_message", "More")]);
    for _ in 0..10 {
        driver.tick();
    }
    assert_eq!(marked(&steady), 0);
    driver.key(KeyCode::Char('q'));
    for _ in 0..10 {
        driver.tick();
    }
    steady
        .wait_for_request(|body| serde_json::to_value(body).unwrap()["type"] == "thread_mark_read");
}

#[test]
fn a_copy_reaches_the_outer_terminal_as_osc_52() {
    let scratch = Scratch::new("copy-mode");
    let steady = FakeSteady::listen(scratch.socket(), build::current());
    let _steady = a_steady_at("$ make\r\nall good\r\n$ ", steady);
    let mut command = Command::new(env!("CARGO_BIN_EXE_stead"));
    command
        .env("STEAD_HOME", scratch.home())
        .current_dir(&scratch.root);
    let mut pty = Pty::spawn(command, true);
    pty.wait_until_shown("all good");
    // From the composer, copy mode is on the conversation, which has nothing yet.
    pty.send("\0[");
    pty.wait_until_shown("There is nothing to copy yet");
    // Over the conversation and the sidebar to the Pane.
    pty.send("\x1b[27u");
    pty.send("\x17w\x17w");
    pty.send("\0[");
    pty.wait_until_shown("copy mode");
    pty.send("kVy");
    pty.wait_until_hidden("copy mode");
    // "all good" in base64.
    assert!(pty.has_written("\x1b]52;c;YWxsIGdvb2Q="));
}
