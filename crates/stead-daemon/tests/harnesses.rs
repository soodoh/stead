//! Threads whose Harness runs: a real Steady, real `steady hold` holders and
//! `stead-fake-harness` as Claude, driven through `stead-client`.

mod common;

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use common::claude::{FakeClaude, Follower, outcomes, says, session_after, shape};
use common::{Home, PATIENCE, wait_for};
use serde_json::json;
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{Action, Scenario, TurnSpec};
use stead_holder::client::HolderClient;
use stead_holder::protocol::{HolderMessage, Signal};
use stead_holder::spool::Record;
use stead_protocol::thread::ThreadState;
use stead_protocol::thread_log::{InterruptReason, ItemKind, TurnOutcome};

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
            "completed"
        ]
    );
    assert_eq!(items[0].id, item_id, "the echo adds no second message");
    assert!(items[0].anchor.is_some(), "the echo anchors the message");
    assert!(items[1].turn_id.is_some());
    assert!(
        items[2..]
            .iter()
            .all(|item| item.turn_id == items[1].turn_id)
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
        shape(&items)[4..],
        ["user: Second", "started", "assistant: Two", "completed"]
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
    assert_eq!(thread.state(), ThreadState::Idle);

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
        ["user: Again", "started", "assistant: Better", "completed"]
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
    // Each message races the exit of the process that answered the last one.
    for turn in 1..=8 {
        thread.send(&format!("Message {turn}"));
        let items = thread.wait_for_turns(turn);
        assert_eq!(items.len(), turn * 4, "{:#?}", shape(&items));
        assert_eq!(outcomes(&items)[turn - 1], TurnOutcome::Completed);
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
    assert_eq!(
        shape(&thread.wait_for_turns(1)),
        ["user: Hello?", "started", "failed"]
    );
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
        ["user: Anyone?", "started", "failed"]
    );
    assert_eq!(thread.state(), ThreadState::Idle);

    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("Here")));
    thread.send("And now?");
    let items = thread.wait_for_turns(2);
    assert_eq!(
        shape(&items)[3..],
        ["user: And now?", "started", "assistant: Here", "completed"]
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
    assert_eq!(thread.state(), ThreadState::Idle);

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
    let thread_id = thread.thread_id.clone();
    drop(thread);
    drop(steady);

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
            "completed",
            "user: Second",
            "started",
            "assistant: Two",
            "completed"
        ]
    );
    assert_eq!(claude.received(), ["initialize", "First", "Second"]);
    assert_eq!(claude.launches().len(), 1);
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
        [format!("assistant: {}", burst(300)), "completed".to_owned()]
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
    let thread_id = thread.thread_id.clone();
    drop(thread);
    drop(steady);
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
    holder.read_from(0).unwrap();
    let exit = loop {
        match holder.next_message_timeout(PATIENCE).unwrap().unwrap() {
            HolderMessage::Record(record) if matches!(record.record, Record::Exit { .. }) => {
                break record.seq;
            }
            HolderMessage::CursorOutOfRange { acknowledged, .. } => {
                holder.read_from(acknowledged).unwrap();
            }
            _ => {}
        }
    };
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
    assert_eq!(threads[0].state(), ThreadState::Idle);
    for thread in &threads[1..] {
        assert_eq!(thread.state(), ThreadState::Working);
    }
}
