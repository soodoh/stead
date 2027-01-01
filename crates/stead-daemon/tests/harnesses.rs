//! Threads whose Harness runs: a real Steady, real `steady hold` holders and
//! `stead-fake-harness` as Claude, driven through `stead-client`.

mod common;

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use common::claude::{
    FakeClaude, Follower, outcomes, read_complete_stdin_log, says, session_after, shape,
};
use common::diagnostics::WaitForNoProcess;
use common::pi::FakePi;
use common::{Home, PATIENCE, wait_for};
use serde_json::json;
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{Action, HoldSpec, Scenario, TurnSpec, read_stdin_log};
use stead_holder::client::{HolderClient, HolderSpawnRequest, SpawnSpec, spawn_detached};
use stead_holder::paths::{HolderId, HolderPaths};
use stead_holder::protocol::{HolderMessage, Signal};
use stead_holder::spool::{CommandId, Record, Seq};
use stead_protocol::thread::ThreadState;
use stead_protocol::thread_log::{InterruptReason, ItemKind, ThreadId, TurnOutcome};

/// How the tests' Steady runs, answering the requests a released one does.
fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

#[test]
fn a_message_starts_a_turn_that_streams_into_the_thread_log() {
    let home = Home::new();
    let turn = TurnSpec::new()
        .with_action(Action::thinking(["Let me ", "think."]))
        .with_action(Action::text(["Hello", ", ", "world"]));
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(turn));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    let item_id = thread.send("Hi");

    let items = thread.wait_for_turns(1);
    assert_eq!(
        shape(&items),
        [
            "user: Hi",
            "started",
            "reasoning: Let me think.",
            "assistant: Hello, world",
            "context: 10/None",
            "completed"
        ]
    );
    assert_eq!(items[0].id, item_id, "the echo adds no second message");
    assert!(items[0].anchor.is_some(), "the echo anchors the message");
    assert!(items[1].turn_id.is_some());
    assert!(
        items.iter().all(|item| item.turn_id == items[1].turn_id),
        "the message and all that follows are in its Turn: {items:#?}"
    );
    assert_eq!(thread.state(), ThreadState::Idle);
    assert_eq!(claude.received(), ["initialize", "Hi"]);

    // Another client sees the same Thread.
    let (client, _) = home.connect();
    let other = Follower::follow(client, thread.thread_id.clone());
    assert_eq!(other.wait_for_turns(1), items);
}

#[test]
fn one_process_runs_a_threads_turns() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(says("One"))
        .with_turn(says("Two"));
    let claude = FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    thread.wait_for_turns(1);
    thread.send("Second");
    let items = thread.wait_for_turns(2);
    assert_eq!(
        shape(&items)[5..],
        [
            "user: Second",
            "started",
            "assistant: Two",
            "context: 10/None",
            "completed"
        ]
    );
    assert_eq!(claude.received(), ["initialize", "First", "Second"]);
    assert_eq!(claude.launches().len(), 1);
}

#[test]
fn tool_calls_keep_their_input_output_and_status() {
    let home = Home::new();
    let turn = TurnSpec::new()
        .with_action(Action::tool_use("t1", "Bash", json!({ "command": "ls" })))
        .with_action(Action::tool_result("t1", json!("README.md"), false))
        .with_action(Action::tool_use("t2", "Read", json!({ "file_path": "/x" })))
        .with_action(Action::tool_result("t2", json!("no such file"), true));
    FakeClaude::install(&home, &Scenario::claude().with_turn(turn));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Look around");
    let items = thread.wait_for_turns(1);
    assert_eq!(
        shape(&items)[2..],
        [
            "Bash: README.md (Completed)",
            "context: 10/None",
            "Read: no such file (Failed)",
            "completed"
        ]
    );
    let ItemKind::ToolCall { input, .. } = &items[2].kind else {
        panic!("not a tool call: {:?}", items[2]);
    };
    assert_eq!(*input, json!({ "command": "ls" }));
}

#[test]
fn an_interrupt_ends_the_turn_and_the_next_message_starts_another() {
    let home = Home::new();
    let waits = says("Working").with_action(Action::wait_for_interrupt());
    let scenario = Scenario::claude().with_turn(waits).with_turn(says("Done"));
    let claude = FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("Working");
    assert_eq!(thread.state(), ThreadState::Working);
    thread.interrupt();
    let by_user = TurnOutcome::Interrupted {
        reason: InterruptReason::User,
    };
    assert_eq!(outcomes(&thread.wait_for_turns(1)), [by_user]);
    assert_eq!(thread.state(), ThreadState::Interrupted);

    thread.send("Again");
    let items = thread.wait_for_turns(2);
    assert_eq!(outcomes(&items), [by_user, TurnOutcome::Completed]);
    assert_eq!(
        claude.received(),
        ["initialize", "Go", "interrupt", "Again"]
    );
}

#[test]
fn a_harness_that_exits_mid_turn_fails_it_and_is_resumed_by_the_next_message() {
    let home = Home::new();
    let dies = says("Oh no")
        .with_action(Action::tool_use(
            "t1",
            "Bash",
            json!({ "command": "crash" }),
        ))
        .with_action(Action::exit(3));
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(dies));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    let items = thread.wait_for_turns(1);
    assert_eq!(
        shape(&items)[2..],
        ["assistant: Oh no", "Bash:  (Failed)", "failed"]
    );
    assert_eq!(thread.state(), ThreadState::Idle);
    // The holder ends once its exit record is acknowledged, and takes its files along.
    wait_for("the end of the holder", || {
        (home.holder_sockets().is_empty() && home.spools().is_empty()).then_some(())
    });
    assert_eq!(
        claude.launches().len(),
        1,
        "nothing runs until it is needed"
    );

    claude.script(&Scenario::claude().with_turn(says("Better")));
    thread.send("Again");
    let items = thread.wait_for_turns(2);
    assert_eq!(
        shape(&items)[5..],
        [
            "user: Again",
            "started",
            "assistant: Better",
            "context: 10/None",
            "completed"
        ]
    );
    let launches = claude.launches();
    assert_eq!(launches.len(), 2);
    let session = session_after(&launches[0].1, "--session-id");
    assert!(session.is_some(), "{launches:?}");
    assert_eq!(session_after(&launches[1].1, "--resume"), session);
    assert_eq!(
        claude.received(),
        ["initialize", "Go", "initialize", "Again"]
    );
}

#[test]
fn a_turn_the_harness_finished_before_it_exited_stays_finished() {
    let home = Home::new();
    let mut scenario = Scenario::claude().with_turn(says("Bye"));
    scenario.exit_after_turns = true;
    let claude = FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    // Wait for each process to finish exiting before sending the next message, so Steady
    // ingests the exit instead of writing the next prompt into a dying process's stdin pipe
    // (input recorded as written is never replayed).
    for turn in 1..=8 {
        thread.send(&format!("Message {turn}"));
        let items = thread.wait_for_turns(turn);
        assert_eq!(items.len(), turn * 5, "{:#?}", shape(&items));
        assert_eq!(outcomes(&items)[turn - 1], TurnOutcome::Completed);
        home.wait_for_no_process();
    }
    let received = claude.received();
    let prompts: Vec<_> = received
        .iter()
        .filter(|text| *text != "initialize")
        .collect();
    let sent: Vec<_> = (1..=8).map(|turn| format!("Message {turn}")).collect();
    assert_eq!(prompts, sent.iter().collect::<Vec<_>>());
}

#[test]
fn a_harness_that_exits_without_taking_the_message_fails_its_turn() {
    let home = Home::new();
    home.install("exit 1");
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Hello?");
    let items = thread.wait_for_turns(1);
    assert_eq!(shape(&items), ["user: Hello?", "started", "failed"]);
    assert!(items[1].turn_id.is_some());
    assert_eq!(items[0].turn_id, items[1].turn_id);
    assert_eq!(thread.state(), ThreadState::Idle);
}

#[test]
fn a_harness_that_cannot_be_started_fails_the_turn_until_it_can() {
    let home = Home::new();
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Anyone?");
    assert_eq!(
        shape(&thread.wait_for_turns(1)),
        [
            "user: Anyone?",
            "started",
            "notice: Stead couldn't start the Harness: the Harness profile `claude` runs \
             `claude`, which isn't on Steady's PATH",
            "failed"
        ]
    );
    assert_eq!(thread.state(), ThreadState::Idle);

    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("Here")));
    thread.send("And now?");
    let items = thread.wait_for_turns(2);
    assert_eq!(
        shape(&items)[4..],
        [
            "user: And now?",
            "started",
            "assistant: Here",
            "context: 10/None",
            "completed"
        ]
    );
    assert_eq!(claude.received(), ["initialize", "And now?"]);
}

/// The text of a long streamed message, with every chunk told apart.
fn burst(chunks: usize) -> String {
    (0..chunks).map(|chunk| format!("w{chunk}")).collect()
}

#[test]
fn a_dropped_holder_connection_neither_loses_nor_repeats_anything() {
    const CUTS: usize = 20;
    let home = Home::new();
    let first = TurnSpec::new().with_action(Action::text_burst(300, "w", true, 2));
    let mut scenario = Scenario::claude().with_turn(first);
    for cut in 0..CUTS {
        scenario = scenario.with_turn(says(&format!("Answer {cut}")));
    }
    let claude = FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("w0");
    let [socket] = home.holder_sockets().try_into().unwrap();
    for cut in 0..CUTS {
        thread.send(&format!("Message {cut}"));
        // A holder drops its connection for a newer one, so this cuts Steady off while it is
        // reading the burst and sending the message. Steady connecting again can cut this
        // one off in turn, which is no failure.
        let _ = HolderClient::connect(&socket);
        thread::sleep(Duration::from_millis(15));
    }

    let items = thread.wait_for_turns(1 + CUTS);
    let said: Vec<_> = shape(&items)
        .into_iter()
        .filter(|item| item.starts_with("assistant"))
        .collect();
    let mut expected = vec![format!("assistant: {}", burst(300))];
    expected.extend((0..CUTS).map(|cut| format!("assistant: Answer {cut}")));
    assert_eq!(said, expected);
    let mut sent = vec!["initialize".to_owned(), "Go".to_owned()];
    sent.extend((0..CUTS).map(|cut| format!("Message {cut}")));
    assert_eq!(claude.received(), sent);
    assert_eq!(claude.launches().len(), 1);
}

#[test]
fn a_lost_holder_interrupts_the_turn_and_the_next_message_resumes_the_session() {
    let home = Home::new();
    home.configure("[threads]\ncontinue_after_interruption = false");
    let waits = says("Working").with_action(Action::wait_for_interrupt());
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(waits));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("Working");
    let (holder, _) = claude.launches()[0];
    // SAFETY: kill(2) has no memory effects.
    unsafe { libc::kill(holder, libc::SIGKILL) };
    let lost = TurnOutcome::Interrupted {
        reason: InterruptReason::HolderLost,
    };
    assert_eq!(outcomes(&thread.wait_for_turns(1)), [lost]);
    assert_eq!(thread.state(), ThreadState::Interrupted);

    claude.script(&Scenario::claude().with_turn(says("Back")));
    thread.send("Again");
    let items = thread.wait_for_turns(2);
    assert_eq!(outcomes(&items), [lost, TurnOutcome::Completed]);
    let launches = claude.launches();
    assert_eq!(
        session_after(&launches[1].1, "--resume"),
        session_after(&launches[0].1, "--session-id")
    );
}

#[test]
fn a_restarted_steady_goes_on_with_the_process_the_last_one_left() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(says("One"))
        .with_turn(says("Two"));
    let claude = FakeClaude::install(&home, &scenario);
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    thread.wait_for_turns(1);
    let thread_id = thread.stop_with(steady);

    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let thread = Follower::follow(client, thread_id);
    thread.send("Second");
    let items = thread.wait_for_turns(2);
    assert_eq!(
        shape(&items),
        [
            "user: First",
            "started",
            "assistant: One",
            "context: 10/None",
            "completed",
            "user: Second",
            "started",
            "assistant: Two",
            "context: 10/None",
            "completed"
        ]
    );
    assert_eq!(claude.received(), ["initialize", "First", "Second"]);
    assert_eq!(claude.launches().len(), 1);
}

/// Waits until a holder has spooled a record that passes `is_it`, and returns its seq. It
/// acknowledges nothing.
fn wait_in_spool(holder: &mut HolderClient, is_it: impl Fn(&Record) -> bool) -> Seq {
    holder.read_from(0).unwrap();
    loop {
        match holder.next_message_timeout(PATIENCE).unwrap().unwrap() {
            HolderMessage::Record(record) if is_it(&record.record) => return record.seq,
            HolderMessage::CursorOutOfRange { acknowledged, .. } => {
                holder.read_from(acknowledged).unwrap();
            }
            _ => {}
        }
    }
}

/// Runs `change` on the home's database, from outside any Steady.
fn tamper(home: &Home, change: &str) {
    let database = rusqlite::Connection::open(home.paths().database()).unwrap();
    database.busy_timeout(PATIENCE).unwrap();
    database.execute_batch(change).unwrap();
}

/// Makes every commit of a batch fail, as a full disk would.
const FAIL_COMMITS: &str = "CREATE TRIGGER fails BEFORE UPDATE OF cursor ON holders
                            BEGIN SELECT RAISE(ABORT, 'a test fails this'); END";

#[test]
fn a_batch_that_fails_to_commit_is_read_again() {
    let home = Home::new();
    let turn = TurnSpec::new().with_action(Action::text_burst(300, "w", true, 2));
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(turn));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("w0");
    let [socket] = home.holder_sockets().try_into().unwrap();
    tamper(&home, FAIL_COMMITS);
    // Some of the batches that fail are the last of their connection.
    for _ in 0..20 {
        let _ = HolderClient::connect(&socket);
        thread::sleep(Duration::from_millis(10));
    }
    tamper(&home, "DROP TRIGGER fails");
    let items = thread.wait_for_turns(1);
    assert_eq!(
        shape(&items)[2..],
        [
            format!("assistant: {}", burst(300)),
            "context: 10/None".to_owned(),
            "completed".to_owned()
        ]
    );
    assert_eq!(claude.received(), ["initialize", "Go"]);
}

#[test]
fn a_steady_that_cannot_commit_still_stops_and_the_next_one_goes_on() {
    let home = Home::new();
    let turn = TurnSpec::new().with_action(Action::text_burst(200, "w", true, 1));
    let claude = FakeClaude::install(
        &home,
        &Scenario::claude().with_turn(turn).with_turn(says("Two")),
    );
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("w0");
    tamper(&home, FAIL_COMMITS);
    // Accepted, but it can't reach the Harness before this Steady stops.
    thread::sleep(Duration::from_millis(50));
    thread.send("Again");
    let thread_id = thread.stop_with(steady);
    tamper(&home, "DROP TRIGGER fails");

    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let thread = Follower::follow(client, thread_id);
    let said: Vec<_> = shape(&thread.wait_for_turns(2))
        .into_iter()
        .filter(|item| item.starts_with("assistant"))
        .collect();
    assert_eq!(
        said,
        [
            format!("assistant: {}", burst(200)),
            "assistant: Two".to_owned()
        ]
    );
    assert_eq!(claude.received(), ["initialize", "Go", "Again"]);
}

#[test]
fn a_holder_whose_exit_was_never_acknowledged_is_ended_by_the_next_steady() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("One")));
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    thread.wait_for_turns(1);
    drop(thread);
    drop(steady);
    let [socket] = home.holder_sockets().try_into().unwrap();
    // The process exits, and Steady commits that and crashes before it can say so.
    let mut holder = HolderClient::connect(&socket).unwrap();
    holder.signal(Signal::Kill).unwrap();
    let exit = wait_in_spool(&mut holder, |record| matches!(record, Record::Exit { .. }));
    drop(holder);
    tamper(
        &home,
        &format!(
            r#"UPDATE holders SET state = '"exited"', cursor = {exit};
               UPDATE harness_sessions SET holder_id = NULL, adapter_state = NULL;"#
        ),
    );

    let _steady = home.start(options(&home));
    wait_for("the end of the holder", || {
        (home.holder_sockets().is_empty() && home.spools().is_empty()).then_some(())
    });
    assert_eq!(claude.launches().len(), 1);
}

#[test]
fn a_turn_that_finishes_while_no_steady_runs_is_in_the_log_before_clients_connect() {
    let home = Home::new();
    // The burst stops partway until the first Steady has stopped, so a slow machine can't let
    // the Turn end before that. The fake harness gives up holding it after 30 s.
    let release = home.paths().database().with_file_name("release-the-burst");
    let hold = HoldSpec {
        before_chunk: 10,
        until_exists: release.clone(),
    };
    let turn = TurnSpec::new().with_action(Action::held_text_burst(300, "w", true, 3, hold));
    let claude = FakeClaude::install(
        &home,
        &Scenario::claude().with_turn(turn).with_turn(says("Two")),
    );
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("w0");
    let thread_id = thread.stop_with(steady);
    fs::write(&release, "").unwrap();
    let [socket] = home.holder_sockets().try_into().unwrap();
    let mut holder = HolderClient::connect(&socket).unwrap();
    wait_in_spool(&mut holder, |record| {
        matches!(record, Record::Output { bytes, .. }
            if String::from_utf8_lossy(bytes).contains(r#""type":"result""#))
    });
    drop(holder);

    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let thread = Follower::follow(client, thread_id);
    // Nobody has sent it anything since, and the first answer already has the whole Turn.
    assert_eq!(thread.state(), ThreadState::Idle);
    let said = format!("assistant: {}", burst(300));
    assert_eq!(
        shape(&thread.wait_for_turns(1)),
        [
            "user: Go",
            "started",
            &said,
            "context: 10/None",
            "completed"
        ]
    );
    thread.send("Again");
    assert_eq!(
        shape(&thread.wait_for_turns(2))[5..],
        [
            "user: Again",
            "started",
            "assistant: Two",
            "context: 10/None",
            "completed"
        ]
    );
    assert_eq!(claude.received(), ["initialize", "Go", "Again"]);
    assert_eq!(claude.launches().len(), 1);
}

#[test]
fn a_command_whose_writing_was_never_committed_is_sent_again_and_written_once() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(says("One"))
        .with_turn(says("Two"));
    let claude = FakeClaude::install(&home, &scenario);
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    thread.wait_for_turns(1);
    // The next message reaches the Harness, but Steady can't commit that it did.
    tamper(
        &home,
        "CREATE TRIGGER fails BEFORE DELETE ON outbox
         BEGIN SELECT RAISE(ABORT, 'a test fails this'); END",
    );
    thread.send("Second");
    wait_for("the message", || claude.was_sent("Second").then_some(()));
    let thread_id = thread.stop_with(steady);
    tamper(&home, "DROP TRIGGER fails");

    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let thread = Follower::follow(client, thread_id);
    assert_eq!(
        shape(&thread.wait_for_turns(2))[5..],
        [
            "user: Second",
            "started",
            "assistant: Two",
            "context: 10/None",
            "completed"
        ]
    );
    assert_eq!(claude.received(), ["initialize", "First", "Second"]);
}

/// Kills a home's only holder, as a crash of it would.
fn kill_holder(home: &Home, claude: &FakeClaude) {
    let [socket] = home.holder_sockets().try_into().unwrap();
    let (holder, _) = claude.launches()[0];
    // SAFETY: kill(2) has no memory effects.
    unsafe { libc::kill(holder, libc::SIGKILL) };
    wait_for("the end of the holder", || {
        UnixStream::connect(&socket).is_err().then_some(())
    });
}

/// What the registry says of each holder, oldest first.
fn holder_states(home: &Home) -> Vec<String> {
    let database = rusqlite::Connection::open(home.paths().database()).unwrap();
    let mut states = database
        .prepare("SELECT json_extract(state, '$') FROM holders ORDER BY rowid")
        .unwrap();
    let states = states.query_map([], |row| row.get(0)).unwrap();
    states.collect::<rusqlite::Result<_>>().unwrap()
}

#[test]
fn a_holder_that_died_while_no_steady_ran_interrupts_its_turn() {
    let home = Home::new();
    home.configure("[threads]\ncontinue_after_interruption = false");
    let waits = says("Working").with_action(Action::wait_for_interrupt());
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(waits));
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("Working");
    let thread_id = thread.stop_with(steady);
    // Its socket is still there, but refuses connections.
    kill_holder(&home, &claude);
    assert_eq!(home.holder_sockets().len(), 1);

    let _steady = home.start(options(&home));
    assert_eq!(holder_states(&home), ["lost"]);
    let (client, _) = home.connect();
    let thread = Follower::follow(client, thread_id);
    assert_eq!(thread.state(), ThreadState::Interrupted);
    assert_eq!(
        shape(&thread.wait_for_turns(1)),
        [
            "user: Go",
            "started",
            "assistant: Working",
            "interrupted: HolderLost"
        ]
    );

    claude.script(&Scenario::claude().with_turn(says("Back")));
    thread.send("Again");
    assert_eq!(
        shape(&thread.wait_for_turns(2))[4..],
        [
            "user: Again",
            "started",
            "assistant: Back",
            "context: 10/None",
            "completed"
        ]
    );
}

#[test]
fn an_idle_threads_dead_holder_leaves_no_trace_in_its_log() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("One")));
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    let items = thread.wait_for_turns(1);
    let thread_id = thread.stop_with(steady);
    kill_holder(&home, &claude);
    // After a reboot the runtime directory is empty.
    for socket in home.holder_sockets() {
        fs::remove_file(socket).unwrap();
    }

    let _steady = home.start(options(&home));
    assert_eq!(holder_states(&home), ["lost"]);
    let (client, _) = home.connect();
    let thread = Follower::follow(client, thread_id);
    assert_eq!(thread.wait_for_turns(1), items);
    assert_eq!(claude.launches().len(), 1);
}

/// A Thread that was sent `text`, on a Steady that stopped while it was starting the holder:
/// the holder is up, and still `spawning` in the registry.
fn stopped_while_spawning(home: &Home, claude: &FakeClaude, text: &str) -> ThreadId {
    let steady = home.start(options(home));
    let thread = Follower::of_a_new_thread(home);
    tamper(
        home,
        r#"CREATE TRIGGER fails BEFORE UPDATE OF state ON holders WHEN NEW.state = '"running"'
           BEGIN SELECT RAISE(ABORT, 'a test fails this'); END"#,
    );
    thread.send(text);
    wait_for("the holder", || {
        (!claude.launches().is_empty()).then_some(())
    });
    let thread_id = thread.stop_with(steady);
    tamper(home, "DROP TRIGGER fails");
    assert_eq!(holder_states(home), ["spawning"]);
    thread_id
}

#[test]
fn a_holder_that_came_up_after_its_steady_stopped_is_used_by_the_next_one() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("Hello")));
    let thread_id = stopped_while_spawning(&home, &claude, "Hi");
    // It is still coming up when the next Steady looks for it.
    let [socket] = home.holder_sockets().try_into().unwrap();
    let aside = socket.with_extension("aside");
    fs::rename(&socket, &aside).unwrap();
    let coming_up = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        fs::rename(&aside, &socket).unwrap();
    });

    let _steady = home.start(options(&home));
    coming_up.join().unwrap();
    assert_eq!(holder_states(&home), ["running"]);
    let (client, _) = home.connect();
    let thread = Follower::follow(client, thread_id);
    assert_eq!(
        shape(&thread.wait_for_turns(1)),
        [
            "user: Hi",
            "started",
            "assistant: Hello",
            "context: 10/None",
            "completed"
        ]
    );
    assert_eq!(claude.received(), ["initialize", "Hi"]);
    assert_eq!(claude.launches().len(), 1);
}

#[test]
fn a_holder_that_never_came_up_has_no_effect_on_the_turn() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("Hello")));
    let thread_id = stopped_while_spawning(&home, &claude, "Hi");
    kill_holder(&home, &claude);
    // The message had already outlived one process, which is as many as it may. It was never
    // sent to this one, so that doesn't count as another.
    tamper(&home, "UPDATE outbox SET retried = 1");

    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let thread = Follower::follow(client, thread_id);
    assert_eq!(
        shape(&thread.wait_for_turns(1)),
        [
            "user: Hi",
            "started",
            "assistant: Hello",
            "context: 10/None",
            "completed"
        ]
    );
    assert_eq!(holder_states(&home), ["lost", "running"]);
    assert_eq!(claude.received(), ["initialize", "Hi"]);
}

#[cfg(target_os = "linux")]
#[test]
fn harness_oom_score_adj_raises_child_only_and_zero_disables() {
    let score = |path: &str| -> i32 { fs::read_to_string(path).unwrap().trim().parse().unwrap() };
    let inherited = score("/proc/self/oom_score_adj");
    let custom = (inherited + (1000 - inherited) / 2).clamp(1, 1000);

    for (configured, expected) in [(custom, custom), (0, inherited)] {
        let home = Home::new();
        home.configure(&format!("[harness]\noom_score_adj = {configured}\n"));
        let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("Ready")));
        let child_score = home.root().join("child-oom");
        let tmp_score = home.root().join("child-oom.tmp");
        claude.on_launch(&format!(
            "cat /proc/self/oom_score_adj > '{}' && mv '{}' '{}'",
            tmp_score.display(),
            tmp_score.display(),
            child_score.display()
        ));

        let _steady = home.start(options(&home));
        let thread = Follower::of_a_new_thread(&home);
        thread.send("Check OOM");
        thread.wait_for_turns(1);

        let actual: i32 = fs::read_to_string(&child_score)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            actual, expected,
            "configured harness.oom_score_adj={configured}"
        );
        let (holder_pid, _) = claude.launches()[0];
        assert_eq!(
            score(&format!("/proc/{holder_pid}/oom_score_adj")),
            inherited,
            "holder must keep inherited oom_score_adj"
        );
        assert_eq!(
            score("/proc/self/oom_score_adj"),
            inherited,
            "Steady must keep inherited oom_score_adj"
        );
    }
}

#[test]
fn steady_logs_warning_when_holder_falls_back_to_setsid() {
    let mut scratch = common::process::Scratch::new();
    scratch.configure(common::NO_AUTO_TITLES);
    FakeClaude::install_at(
        &scratch.bin().join("claude"),
        &Scenario::claude().with_turn(says("Fallback ok")),
    );
    scratch.serve();

    let thread = Follower::of_a_new_thread_on(scratch.connect());
    thread.send("Hello");
    thread.wait_for_turns(1);

    let warned = scratch.log_lines().into_iter().any(|line| {
        line["level"] == "WARN"
            && line["fields"]["message"] == "holder fell back to setsid"
            && line["fields"]["warning"]
                .as_str()
                .is_some_and(|w| w.contains("setsid"))
    });
    assert!(
        warned,
        "expected WARN entry in steady.log for setsid fallback, got: {:?}",
        scratch.log_lines()
    );
}

#[test]
fn a_stuck_holder_does_not_keep_clients_out() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(says("One"))
        .with_turn(says("Two"));
    let claude = FakeClaude::install(&home, &scenario);
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    thread.wait_for_turns(1);
    let thread_id = thread.stop_with(steady);
    let (holder, _) = claude.launches()[0];

    // SAFETY: kill(2) has no memory effects.
    unsafe { libc::kill(holder, libc::SIGSTOP) };
    // It returns once connections are accepted.
    let _steady = home.start(options(&home));
    // SAFETY: as above.
    unsafe { libc::kill(holder, libc::SIGCONT) };

    // The holder is recovered as soon as it answers.
    let (client, _) = home.connect();
    let thread = Follower::follow(client, thread_id);
    thread.send("Second");
    assert_eq!(
        shape(&thread.wait_for_turns(2))[5..],
        [
            "user: Second",
            "started",
            "assistant: Two",
            "context: 10/None",
            "completed"
        ]
    );
    assert_eq!(claude.launches().len(), 1);
}

#[test]
fn a_holder_that_the_registry_does_not_know_is_left_running() {
    let home = Home::new();
    let paths = home.paths();
    let id = HolderId::new("orphan").unwrap();
    let holder = HolderSpawnRequest::new(
        env!("CARGO_BIN_EXE_steady"),
        id.clone(),
        HolderPaths::from_dirs(&paths.runtime, &paths.state, &id),
        SpawnSpec::new("cat", "/"),
    );
    let orphan = spawn_detached(&holder).unwrap();

    FakeClaude::install(&home, &Scenario::claude().with_turn(says("Hello")));
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Hi");
    thread.wait_for_turns(1);
    thread.stop_with(steady);
    let _steady = home.start(options(&home));

    // Its process still answers.
    let mut holder = HolderClient::connect(&orphan.paths.socket).unwrap();
    holder
        .write_input(CommandId::new("ping"), b"still here\n")
        .unwrap();
    wait_in_spool(
        &mut holder,
        |record| matches!(record, Record::Output { bytes, .. } if bytes == b"still here\n"),
    );
}

#[test]
fn threads_run_side_by_side() {
    let home = Home::new();
    let waits = says("Working").with_action(Action::wait_for_interrupt());
    FakeClaude::install(&home, &Scenario::claude().with_turn(waits));
    let _steady = home.start(options(&home));
    let threads: Vec<_> = (0..4).map(|_| Follower::of_a_new_thread(&home)).collect();
    for thread in &threads {
        thread.send("Go");
    }
    for thread in &threads {
        thread.wait_for_text("Working");
    }
    // The others work on while one ends.
    threads[0].interrupt();
    threads[0].wait_for_turns(1);
    assert_eq!(threads[0].state(), ThreadState::Interrupted);
    for thread in &threads[1..] {
        assert_eq!(thread.state(), ThreadState::Working);
    }
}

/// Writes `complete` followed by an unfinished `head`, then appends `tail` from another thread.
fn finish_line_later(
    stdin_log: &Path,
    complete: &str,
    head: &str,
    tail: &'static str,
) -> thread::JoinHandle<()> {
    fs::write(stdin_log, format!("{complete}{head}")).unwrap();
    let path = stdin_log.to_owned();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(tail.as_bytes()).unwrap();
    })
}

#[test]
fn received_waits_for_a_half_written_last_line() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &Scenario::claude());
    let stdin_log = home.claude().with_file_name("fake").join("stdin.jsonl");
    let complete = concat!(
        r#"{"seq":0,"kind":"control_request","control_subtype":"initialize","request_id":"r0","raw":{"type":"control_request","request_id":"r0","request":{"subtype":"initialize"}}}"#,
        "\n",
        r#"{"seq":1,"kind":"control_request","control_subtype":"apply_flag_settings","request_id":"r1","raw":{"type":"control_request","request_id":"r1","request":{"subtype":"apply_flag_settings","settings":{"autoContinueAtUsageLimit":false}}}}"#,
        "\n",
        r#"{"seq":2,"kind":"control_request","control_subtype":"get_usage","request_id":"r2","raw":{"type":"control_request","request_id":"r2","request":{"subtype":"get_usage"}}}"#,
        "\n",
        r#"{"seq":3,"kind":"control_request","control_subtype":"get_settings","request_id":"r3","raw":{"type":"control_request","request_id":"r3","request":{"subtype":"get_settings"}}}"#,
        "\n",
    );
    let head = r#"{"seq":4,"kind":"user","prompt_text":"Hi"#;
    let tail = concat!(
        r#" there","raw":{"type":"user","message":{"content":"Hi there"}}}"#,
        "\n",
    );
    let writer = finish_line_later(&stdin_log, complete, head, tail);

    assert_eq!(claude.received(), ["initialize", "Hi there"]);
    writer.join().unwrap();
}

#[test]
fn prompts_waits_for_a_half_written_last_line() {
    let home = Home::new();
    let pi = FakePi::install(&home, &Scenario::pi());
    let stdin_log = home.claude().with_file_name("fake-pi").join("stdin.jsonl");
    let complete = concat!(
        r#"{"seq":0,"kind":"rpc_command","prompt_text":"First","control_subtype":"prompt","raw":{"type":"prompt","message":"First"}}"#,
        "\n",
    );
    let head = r#"{"seq":1,"kind":"rpc_command","prompt_text":"Sec"#;
    let tail = concat!(
        r#"ond","control_subtype":"prompt","raw":{"type":"prompt","message":"Second"}}"#,
        "\n",
    );
    let writer = finish_line_later(&stdin_log, complete, head, tail);

    assert_eq!(pi.prompts(), ["First", "Second"]);
    writer.join().unwrap();
}

#[test]
fn a_complete_invalid_json_last_line_still_fails() {
    let home = Home::new();
    let stdin_log = home.paths().state.join("invalid-stdin.jsonl");
    fs::create_dir_all(stdin_log.parent().unwrap()).unwrap();
    let content = concat!(
        r#"{"seq":0,"kind":"user","prompt_text":"First","raw":{"type":"user","message":{"content":"First"}}}"#,
        "\n",
        r#"{"seq":1,"kind":"user","prompt_text":"broken"#,
        "\n",
    );
    fs::write(&stdin_log, content).unwrap();

    for err in [
        read_complete_stdin_log(&stdin_log).unwrap_err(),
        read_stdin_log(&stdin_log).unwrap_err(),
    ] {
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.get_ref()
                .is_some_and(|inner| inner.is::<serde_json::Error>()),
            "expected serde_json parse error, got {err:?}"
        );
    }
}
