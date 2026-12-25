//! `stead` with no arguments, end to end: the real `stead` in a pseudo-terminal, with the
//! real `steady` and `stead-fake-harness`.

mod common;

use std::fs;
use std::process::Command;

use common::e2e::{E2e, kill};
use common::pty::Pty;
use common::wait_for;
use stead_cli::terminal_io::TerminalIo;
use stead_fake_harness::{Action, HoldSpec, Scenario, TurnSpec};
use vt100::MouseProtocolMode;

const CTRL_D: &str = "\u{4}";
const CTRL_C: &str = "\u{3}";
/// `A-B`, which hides or shows the sidebar.
const TOGGLE_SIDEBAR: &str = "\u{1b}B";

/// The sequences that turn on focus reporting and the keyboard enhancement flags, each with
/// the one that turns it off. The emulator doesn't keep track of these.
const FOCUS: [&str; 2] = ["\u{1b}[?1004h", "\u{1b}[?1004l"];
const KEYBOARD: [&str; 2] = ["\u{1b}[>1u", "\u{1b}[<1u"];

/// The real `stead`, with no arguments, in the end-to-end `STEAD_HOME` directory.
fn stead(e2e: &E2e) -> Command {
    let mut command = e2e.stead();
    command.current_dir(e2e.home());
    command
}

#[track_caller]
fn assert_set_up(pty: &Pty) {
    let screen = pty.screen();
    assert!(!pty.is_cooked());
    assert!(screen.alternate_screen());
    assert!(screen.bracketed_paste());
    assert_ne!(screen.mouse_protocol_mode(), MouseProtocolMode::None);
    assert!(pty.has_written(FOCUS[0]));
}

#[track_caller]
fn assert_put_back(pty: &Pty) {
    let screen = pty.screen();
    assert!(!screen.alternate_screen(), "the main screen is back");
    assert!(!screen.hide_cursor(), "the main screen's cursor is back");
    assert!(pty.is_cooked());
    assert!(!screen.bracketed_paste());
    assert_eq!(screen.mouse_protocol_mode(), MouseProtocolMode::None);
    assert!(pty.has_written(FOCUS[1]));
}

/// The number of the row that starts with `text`, after the conversation's gutter.
#[track_caller]
fn row_of(screen: &vt100::Screen, text: &str) -> u16 {
    let (_, columns) = screen.size();
    let row = screen
        .rows(0, columns.get())
        .position(|row| row.trim_start().starts_with(text));
    let row = row.unwrap_or_else(|| panic!("no row starts with {text:?}:\n{}", screen.contents()));
    row.try_into().unwrap()
}

#[test]
fn a_turn_streams_to_its_end_though_steady_is_killed_in_the_middle() {
    const CHUNKS: usize = 60;
    let e2e = E2e::new("tui-kill");
    // The reply stops partway until Steady has been killed, so a slow machine can't let the
    // Turn end before that. The fake harness gives up holding it after 30 s.
    let release = e2e.home().join("release-the-reply");
    let hold = HoldSpec {
        before_chunk: 10,
        until_exists: release.clone(),
    };
    let reply = Action::held_text_burst(CHUNKS, "<", true, 50, hold);
    let turn = TurnSpec::new()
        .with_action(Action::thinking(["Let me count."]))
        .with_action(reply);
    e2e.script_claude(&Scenario::claude().with_turn(turn));

    // Nothing is running, and there is no Thread: `stead` starts Steady and creates one.
    let mut pty = Pty::spawn(stead(&e2e), true);
    pty.wait_until_shown("connected · idle");
    assert_set_up(&pty);
    assert!(pty.has_written(KEYBOARD[0]));
    // Without the sidebar, the rows are the conversation's.
    pty.wait_until_shown("Command Palette");
    pty.send(TOGGLE_SIDEBAR);
    pty.wait_until_hidden("Command Palette");
    pty.send("Count");
    pty.wait_until_shown("› Count");
    pty.send("\r");
    pty.wait_until_shown("<5<6");
    assert!(!pty.screen().contents().contains("Worked"));
    let killed = e2e.steady_pid();
    kill(killed);
    fs::write(&release, "").unwrap();
    let dropped = wait_for(|| pty.has_written("reconnecting").then_some(()));
    assert!(dropped.is_some(), "{}", pty.screen().contents());

    pty.wait_until_shown("Worked for ");
    pty.wait_until_shown("connected · idle");
    // The end of the reply comes at its own pace.
    pty.wait_until_shown(&format!("<{}", CHUNKS - 1));
    assert_ne!(e2e.steady_pid(), killed, "stead started Steady again");
    let screen = pty.screen();
    let (_, columns) = screen.size();
    // The thought folded with the Turn.
    assert!(!screen.contents().contains("Let me count."));
    let worked = row_of(&screen, "Worked for ");
    assert!(screen.cell(worked, 3).unwrap().dim());
    // The reply is one long word, which fills its rows.
    let reply: String = screen
        .rows(0, columns.get())
        .skip(usize::from(worked) + 2)
        .take_while(|row| !row.trim().is_empty())
        .map(|row| row.trim().to_owned())
        .collect();
    let counted: String = (0..CHUNKS).map(|chunk| format!("<{chunk}")).collect();
    assert_eq!(reply, counted);

    quit(&mut pty);
    assert_put_back(&pty);
    assert!(pty.has_written(KEYBOARD[1]));

    // The next `stead` here opens the same Thread, in a terminal without the flags.
    let mut again = Pty::spawn(stead(&e2e), false);
    again.wait_until_shown("Worked for ");
    again.wait_until_shown("│ Count │");
    // The sidebar is as it was left.
    assert!(!again.screen().contents().contains("Command Palette"));
    assert!(!again.has_written(KEYBOARD[0]));
    quit(&mut again);
    assert_put_back(&again);
}

/// Quits from an empty composer, which takes two presses of C-d.
fn quit(pty: &mut Pty) {
    pty.send(CTRL_D);
    pty.wait_until_shown("Press C-d again to quit");
    pty.send(CTRL_D);
    assert_eq!(pty.wait().code(), Some(0));
}

#[test]
fn c_c_interrupts_the_turn_and_then_asks_before_it_quits() {
    let e2e = E2e::new("tui-interrupt");
    let waits = TurnSpec::new()
        .with_action(Action::text(["Working on it"]))
        .with_action(Action::wait_for_interrupt());
    e2e.script_claude(&Scenario::claude().with_turn(waits));
    let mut pty = Pty::spawn(stead(&e2e), true);
    pty.wait_until_shown("connected · idle");
    pty.send("Go\r");
    pty.wait_until_shown("Working on it");
    // Out of INSERT, then to the Turn.
    pty.send(CTRL_C);
    pty.send(CTRL_C);
    pty.wait_until_shown("Turn interrupted (user)");
    pty.wait_until_shown("connected · idle");
    pty.send(CTRL_C);
    pty.wait_until_shown("Press C-c again to quit");
    pty.send(CTRL_C);
    assert_eq!(pty.wait().code(), Some(0));
    assert_put_back(&pty);
}

#[test]
fn a_panic_puts_the_terminal_back_before_it_is_printed() {
    const IN_THE_TERMINAL: &str = "STEAD_TEST_PANICS_IN_THE_TERMINAL";
    if std::env::var_os(IN_THE_TERMINAL).is_some() {
        let _terminal_io = TerminalIo::enter().unwrap();
        panic!("the TUI broke");
    }

    // This test again, in a terminal.
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "--nocapture",
            "a_panic_puts_the_terminal_back_before_it_is_printed",
        ])
        .env(IN_THE_TERMINAL, "1");
    let mut pty = Pty::spawn(command, true);
    assert!(!pty.wait().success());
    // The emulator shows what was printed on the main screen, not on the alternate one.
    let screen = pty.screen().contents();
    assert!(screen.contains("the TUI broke"), "{screen}");
    assert!(pty.has_written("\u{1b}[?1049h"));
    assert!(pty.has_written(KEYBOARD[0]));
    assert!(pty.has_written(KEYBOARD[1]));
    assert_put_back(&pty);
}
