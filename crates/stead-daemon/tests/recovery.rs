//! Going on by itself after a holder was lost or had to be stopped, through `stead-client` against a
//! real Steady.

mod common;

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use common::claude::{FakeClaude, Follower, outcomes, says, session_after, shape};
use common::{Home, PATIENCE, outcome, wait_for};
use serde_json::json;
use stead_daemon::database::{WriteTx, projects, threads};
use stead_daemon::serve::{Options, RunningSteady};
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{Action, ApprovalSpec, HoldSpec, Scenario, TurnSpec};
use stead_holder::client::HolderClient;
use stead_holder::paths::{HolderId, HolderPaths};
use stead_holder::protocol::{self, HolderMessage, PROTOCOL_VERSION};
use stead_holder::spool::Record;
use stead_protocol::project::{Project, ProjectId};
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::thread::ThreadState;
use stead_protocol::thread_log::{
    InterruptReason, Item, ItemKind, MessageSender, SteadReason, SteadReasonKind, ThreadId,
    TurnOutcome,
};

const COMPLETED: TurnOutcome = TurnOutcome::Completed;
const LOST: TurnOutcome = TurnOutcome::Interrupted {
    reason: InterruptReason::HolderLost,
};
const RESTARTED: TurnOutcome = TurnOutcome::Interrupted {
    reason: InterruptReason::SteadyRestart,
};

/// What the agent is told, as the tickets have it.
const CONTINUE: &str =
    "[Stead] This is an automatic message, not from the user.\n\nContinue where you left off";

fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

/// A Turn that says `text`, and then works until it is interrupted.
fn works(text: &str) -> Scenario {
    let turn = says(text).with_action(Action::wait_for_interrupt());
    Scenario::claude().with_turn(turn)
}

/// Kills the holder of the last launch.
fn kill_last_holder(claude: &FakeClaude) {
    let (holder, _) = *claude.launches().last().unwrap();
    // SAFETY: kill(2) has no memory effects.
    unsafe { libc::kill(holder, libc::SIGKILL) };
}

/// Does what [`kill_last_holder`] does while no Steady runs, and waits until the holder is gone.
fn kill_only_holder(home: &Home, claude: &FakeClaude) {
    kill_last_holder(claude);
    let [socket] = home.holder_sockets().try_into().unwrap();
    wait_for("the end of the holder", || {
        UnixStream::connect(&socket).is_err().then_some(())
    });
}

/// The messages from Stead in the log.
fn from_stead(items: &[Item]) -> Vec<&str> {
    let went_on = Some(MessageSender::Stead {
        reasons: vec![SteadReason {
            kind: SteadReasonKind::InterruptedTurn,
            threads: Vec::new(),
        }],
    });
    let messages = items.iter().filter_map(|item| match &item.kind {
        ItemKind::UserMessage { text, sender, .. } if sender.is_some() => {
            assert_eq!(*sender, went_on);
            Some(text.as_str())
        }
        _ => None,
    });
    messages.collect()
}

/// Checks that Steady leaves the Thread alone, once it has recorded that the holder is gone. What it
/// does then, it does in the same transaction.
fn stays_interrupted(claude: &FakeClaude, thread: &Follower, turns: usize) {
    let launches = claude.launches().len();
    let items = thread.wait_for_turns(turns);
    assert_eq!(from_stead(&items), [""; 0]);
    assert_eq!(thread.state(), ThreadState::Interrupted);
    assert_eq!(claude.launches().len(), launches);
}

#[test]
fn a_lost_holder_has_the_agent_go_on_in_its_session() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &works("Working"));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("Working");
    claude.script(&Scenario::claude().with_turn(says("Finished")));
    kill_last_holder(&claude);

    let items = thread.wait_for_turns(2);
    assert_eq!(outcomes(&items), [LOST, COMPLETED]);
    assert_eq!(from_stead(&items), [CONTINUE]);
    let shown = shape(&items);
    assert_eq!(shown[3], "interrupted: HolderLost");
    assert_eq!(shown[5..7], ["started", "assistant: Finished"]);
    assert_eq!(
        claude.received(),
        ["initialize", "Go", "initialize", CONTINUE]
    );
    let launches = claude.launches();
    assert_eq!(launches.len(), 2);
    assert_eq!(
        session_after(&launches[1].1, "--resume"),
        session_after(&launches[0].1, "--session-id")
    );
    assert_eq!(thread.state(), ThreadState::Idle);
}

#[test]
fn an_agent_whose_holder_died_while_no_steady_ran_goes_on_too() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &works("Working"));
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("Working");
    let thread_id = thread.stop_with(steady);
    kill_only_holder(&home, &claude);
    // After a reboot the runtime directory is empty.
    for socket in home.holder_sockets() {
        fs::remove_file(socket).unwrap();
    }
    claude.script(&Scenario::claude().with_turn(says("Finished")));

    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id);
    let items = thread.wait_for_turns(2);
    assert_eq!(outcomes(&items), [LOST, COMPLETED]);
    assert_eq!(from_stead(&items), [CONTINUE]);
}

/// Loses the holder in `times` Turns in a row, each once the agent has said its text. The first Turn
/// runs already.
fn lose_holders(claude: &FakeClaude, thread: &Follower, prefix: &str, times: usize) {
    for time in 0..times {
        thread.wait_for_text(&format!("{prefix} {time}"));
        claude.script(&works(&format!("{prefix} {}", time + 1)));
        kill_last_holder(claude);
    }
}

#[test]
fn the_agent_goes_on_three_times_in_a_row_and_again_after_a_completed_turn() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &works("Try 0"));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    lose_holders(&claude, &thread, "Try", 4);
    let items = thread.wait_for_turns(4);
    assert_eq!(outcomes(&items), [LOST; 4]);
    assert_eq!(from_stead(&items), [CONTINUE; 3]);
    assert_eq!(thread.state(), ThreadState::Interrupted);
    assert_eq!(claude.launches().len(), 4);

    // A message from the user alone doesn't start the count over.
    claude.script(&works("Again 0"));
    thread.send("Again");
    lose_holders(&claude, &thread, "Again", 1);
    let items = thread.wait_for_turns(5);
    assert_eq!(from_stead(&items).len(), 3);
    assert_eq!(thread.state(), ThreadState::Interrupted);

    // A Turn that completes does.
    claude.script(
        &Scenario::claude()
            .with_turn(says("Done"))
            .with_turn(says("Later 0").with_action(Action::wait_for_interrupt())),
    );
    thread.send("Finish");
    thread.wait_for_turns(6);
    thread.send("More");
    lose_holders(&claude, &thread, "Later", 4);
    let items = thread.wait_for_turns(10);
    assert_eq!(from_stead(&items).len(), 6);
    assert_eq!(thread.state(), ThreadState::Interrupted);
}

#[test]
fn a_thread_that_waits_on_the_user_does_not_go_on() {
    let home = Home::new();
    let asks = TurnSpec::new().with_action(Action::Approval(ApprovalSpec {
        request_id: Some("ask".to_owned()),
        tool_use_id: "toolu_ask".to_owned(),
        tool_name: "Bash".to_owned(),
        title: Some("Run ls".to_owned()),
        decision_reason: None,
        input: json!({ "command": "ls" }),
        permission_suggestions: Vec::new(),
        suppress_always_allow_rule: true,
        auto_mode_unchecked: false,
        options: Vec::new(),
        timeout_ms: Some(30_000),
    }));
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(asks));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    wait_for("the approval request", || {
        (thread.state() == ThreadState::WaitingOnUser).then_some(())
    });
    kill_last_holder(&claude);
    stays_interrupted(&claude, &thread, 1);
}

#[test]
fn an_archived_thread_does_not_go_on() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &works("Working"));
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("Working");
    let (thread_id, now) = (thread.thread_id.clone(), (home.options().clock)());
    let archived = move |tx: &mut WriteTx<'_>| threads::set_archived_at(tx, &thread_id, Some(now));
    steady.database().write(archived).unwrap();
    kill_last_holder(&claude);
    stays_interrupted(&claude, &thread, 1);
}

#[test]
fn a_thread_does_not_go_on_where_the_settings_say_so() {
    let home = Home::new();
    home.configure("[threads]\ncontinue_after_interruption = false");
    let claude = FakeClaude::install(&home, &works("Working"));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("Working");
    kill_last_holder(&claude);
    stays_interrupted(&claude, &thread, 1);
}

#[test]
fn a_project_can_say_that_its_threads_go_on() {
    let home = Home::new();
    home.configure(
        "[threads]\ncontinue_after_interruption = false\n\
         [projects.\"/code/stead\".threads]\ncontinue_after_interruption = true",
    );
    let claude = FakeClaude::install(&home, &works("Working"));
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    let (thread_id, now) = (thread.thread_id.clone(), (home.options().clock)());
    let joined = move |tx: &mut WriteTx<'_>| {
        let project = Project {
            id: ProjectId::new("p"),
            path: "/code/stead".to_owned(),
            title: None,
            found_by_root: false,
            missing: false,
            remote_url: None,
        };
        projects::create(tx, &project, now)?;
        threads::link_to_project_at(tx, &thread_id, &project.path, now)
    };
    assert!(steady.database().write(joined).unwrap());
    thread.send("Go");
    thread.wait_for_text("Working");
    claude.script(&Scenario::claude().with_turn(says("Finished")));
    kill_last_holder(&claude);
    assert_eq!(outcomes(&thread.wait_for_turns(2)), [LOST, COMPLETED]);
}

#[test]
fn a_turn_that_the_user_interrupted_does_not_go_on() {
    let home = Home::new();
    // It ignores the interrupt.
    let busy = says("Working").with_action(Action::delay(30_000));
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(busy));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("Working");
    thread.interrupt();
    kill_last_holder(&claude);
    stays_interrupted(&claude, &thread, 1);
}

#[test]
fn an_idle_thread_whose_holder_is_lost_does_not_go_on() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("One")));
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    let before = thread.wait_for_turns(1);
    let thread_id = thread.stop_with(steady);
    kill_only_holder(&home, &claude);
    // It returns once the lost holder is recorded.
    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id);
    assert_eq!(thread.wait_for_turns(1), before);
    assert_eq!(thread.state(), ThreadState::Idle);
    assert_eq!(claude.launches().len(), 1);
}

#[test]
fn an_agent_that_is_still_to_go_on_is_told_so_once() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &works("First"));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("First");
    thread.enqueue("Also this");
    claude.script(&works("Second"));
    kill_last_holder(&claude);
    // The message to go on waits behind this Turn, whose holder is lost too.
    thread.wait_for_text("Second");
    claude.script(&Scenario::claude().with_turn(says("Finished")));
    kill_last_holder(&claude);
    let items = thread.wait_for_turns(3);
    assert_eq!(outcomes(&items), [LOST, LOST, COMPLETED]);
    assert_eq!(from_stead(&items), [CONTINUE]);
}

#[test]
fn what_the_user_queued_goes_first() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &works("Working"));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("Working");
    thread.enqueue("Also this");
    let answers = Scenario::claude().with_turn(says("Did that"));
    claude.script(&answers.with_turn(says("Finished")));
    kill_last_holder(&claude);
    thread.wait_for_turns(3);
    assert_eq!(
        claude.received()[2..],
        ["initialize", "Also this", CONTINUE]
    );
}

/// Asks for something that the Thread does at once.
fn ask(thread: &Follower, body: RequestBody) {
    let request = thread.client.request(body);
    let answer = outcome(&thread.client, request);
    assert!(matches!(answer, Outcome::Result(_)), "{answer:?}");
}

#[test]
fn a_stop_or_an_interrupt_also_ends_what_the_agent_was_to_go_on_with() {
    for is_stop in [true, false] {
        let home = Home::new();
        let claude = FakeClaude::install(&home, &works("First"));
        let _steady = home.start(options(&home));
        let thread = Follower::of_a_new_thread(&home);
        thread.send("Go");
        thread.wait_for_text("First");
        thread.enqueue("Also this");
        let second = says("Second").with_action(Action::wait_for_interrupt());
        claude.script(&Scenario::claude().with_turn(second).with_turn(says("Else")));
        kill_last_holder(&claude);
        // The message to go on waits behind this Turn.
        thread.wait_for_text("Second");
        let thread_id = thread.thread_id.clone();
        ask(
            &thread,
            if is_stop {
                RequestBody::ThreadStop { thread_id }
            } else {
                RequestBody::ThreadInterrupt { thread_id }
            },
        );
        thread.wait_for_turns(2);
        assert_eq!(thread.state(), ThreadState::Interrupted);
        thread.send("Something else");
        let items = thread.wait_for_turns(3);
        assert_eq!(thread.state(), ThreadState::Idle);
        assert_eq!(from_stead(&items), [""; 0]);
        assert_eq!(claude.received().last().unwrap(), "Something else");
    }
}

#[test]
fn a_fresh_session_has_nothing_to_go_on_with() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &works("Working"));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("Working");
    // The next process can't be started, so the message waits for the user.
    let aside = home.claude().with_extension("aside");
    fs::rename(home.claude(), &aside).unwrap();
    kill_last_holder(&claude);
    thread.wait_until("the failed launch", |items| {
        shape(items).iter().any(|it| it.starts_with("notice: "))
    });
    fs::rename(&aside, home.claude()).unwrap();
    claude.script(&Scenario::claude().with_turn(says("Hello")));
    let started = Outcome::Result(ResponseBody::ThreadFreshSessionStarted);
    assert_eq!(thread.try_fresh_session(), started);
    thread.send("Hi");
    let items = thread.wait_for_turns(2);
    assert_eq!(outcomes(&items), [LOST, COMPLETED]);
    assert_eq!(thread.state(), ThreadState::Idle);
    assert_eq!(claude.received()[2..], ["initialize", "Hi"]);
}

/// Has the program that runs as `claude` take everything and answer nothing. It notes what it is
/// sent.
struct Deaf {
    program: PathBuf,
    script: String,
}

impl Deaf {
    fn install(home: &Home) -> Self {
        let program = home.claude();
        let script = fs::read_to_string(&program).unwrap();
        let deaf = Self { program, script };
        let log_launch = common::sh_log_launch(
            "$PPID",
            &deaf
                .program
                .with_file_name("fake/launches")
                .display()
                .to_string(),
        );
        deaf.replace(&format!(
            r#"{log_launch}
            while IFS= read -r line; do
                printf '%s\n' "$line" >> "{}"
                id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
                case "$line" in
                    *'"subtype":"initialize"'*)
                        printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"claude_code_version":"2.1.348","commands":[],"models":[]}}}}}}\n' "$id";;
                    *'"subtype":"get_settings"'*)
                        printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"applied":{{"model":"claude-haiku-5-5","effort":"high"}}}}}}}}\n' "$id";;
                esac
            done"#,
            deaf.heard().display(),
        ));
        deaf
    }

    /// A process that starts has the old program or the new one.
    fn replace(&self, script: &str) {
        let next = self.program.with_extension("next");
        common::write_script(&next, script);
        fs::rename(next, &self.program).unwrap();
    }

    fn heard(&self) -> PathBuf {
        self.program.with_file_name("deaf")
    }

    fn wait_for(&self, text: &str) {
        wait_for("the message", || {
            let heard = fs::read_to_string(self.heard()).unwrap_or_default();
            heard.contains(text).then_some(())
        });
    }

    /// Has the program be what it was before.
    fn undo(&self) {
        self.replace(self.script.trim_start_matches("#!/bin/sh\n"));
    }
}

#[test]
fn an_agent_that_lost_its_first_turn_unsaved_goes_on_with_a_handoff() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("Fixed")));
    // It never takes the message, so there is no session to resume.
    let deaf = Deaf::install(&home);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Fix the parser");
    deaf.wait_for("Fix the parser");
    deaf.undo();
    kill_last_holder(&claude);

    let items = thread.wait_for_turns(2);
    assert_eq!(outcomes(&items), [LOST, COMPLETED]);
    assert!(shape(&items).contains(&"handoff: Recovery Some(0) to 1".to_owned()));
    let received = claude.received();
    let prompt = received.last().unwrap();
    assert!(prompt.contains("User:\nFix the parser\n\n"), "{prompt}");
    assert!(prompt.ends_with(CONTINUE), "{prompt}");
}

#[test]
fn an_agent_that_goes_on_is_told_what_it_may_not_have_read() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("One")));
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    thread.wait_for_turns(1);
    let thread_id = thread.stop_with(steady);
    kill_only_holder(&home, &claude);
    let deaf = Deaf::install(&home);
    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id);
    thread.send("Fix the parser");
    deaf.wait_for("Fix the parser");
    deaf.undo();
    claude.script(&Scenario::claude().with_turn(says("Fixed")));
    kill_last_holder(&claude);

    let items = thread.wait_for_turns(3);
    assert_eq!(outcomes(&items), [COMPLETED, LOST, COMPLETED]);
    let told = format!(
        "{CONTINUE}\n\nYou may not have read this message from the user:\n\nFix the parser"
    );
    assert_eq!(from_stead(&items), [told.as_str()]);
    assert_eq!(claude.received().last().unwrap(), &told);
}

#[test]
fn an_agent_that_goes_on_is_told_where_the_files_are_that_it_may_not_have_read() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("One")));
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    thread.wait_for_turns(1);
    let thread_id = thread.stop_with(steady);
    kill_only_holder(&home, &claude);
    let deaf = Deaf::install(&home);
    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id);
    let ask = |body| {
        let request = thread.client.request(body);
        outcome(&thread.client, request)
    };
    let upload = RequestBody::AttachmentUpload {
        name: "a.log".to_owned(),
        bytes: b"it failed".to_vec(),
    };
    let Outcome::Result(ResponseBody::AttachmentUploaded { attachment }) = ask(upload) else {
        panic!("the file wasn't stored");
    };
    let content_ref = attachment.content_ref;
    let sent = ask(RequestBody::ThreadSend {
        thread_id: thread.thread_id.clone(),
        text: "See [a.log]".to_owned(),
        follow_up: None,
        attachments: vec![content_ref.clone()],
    });
    assert!(matches!(sent, Outcome::Result(_)), "{sent:?}");
    let Outcome::Result(ResponseBody::AttachmentPath { path }) =
        ask(RequestBody::AttachmentPath { content_ref })
    else {
        panic!("the file is nowhere");
    };
    deaf.wait_for("See [a.log]");
    deaf.undo();
    claude.script(&Scenario::claude().with_turn(says("Fixed")));
    kill_last_holder(&claude);

    let items = thread.wait_for_turns(3);
    let told = &from_stead(&items)[0];
    assert!(
        told.ends_with(&format!("See [a.log]\nAttached: {path}")),
        "{told}"
    );
}

/// Answers every connection as a holder of another protocol version does.
fn refuse_as_another_version(socket: &Path) {
    let listener = UnixListener::bind(socket).unwrap();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream): Result<UnixStream, _> = stream else {
                return;
            };
            let _ = stream.read(&mut [0; 1024]);
            let refusal = HolderMessage::Rejected {
                protocol_version: PROTOCOL_VERSION + 1,
                reason: "another version".to_owned(),
            };
            let _ = stream.write_all(&protocol::encode(&refusal).unwrap());
        }
    });
}

/// Waits until the holder has spooled output with `text` in it, and acknowledges nothing.
fn wait_in_spool(socket: &Path, text: &str) {
    let mut holder = HolderClient::connect(socket).unwrap();
    holder.read_from(0).unwrap();
    loop {
        match holder.next_message_timeout(PATIENCE).unwrap().unwrap() {
            HolderMessage::Record(record) => {
                if let Record::Output { bytes, .. } = record.record
                    && String::from_utf8_lossy(&bytes).contains(text)
                {
                    return;
                }
            }
            HolderMessage::CursorOutOfRange { acknowledged, .. } => {
                holder.read_from(acknowledged).unwrap();
            }
            _ => {}
        }
    }
}

/// What [`leave_incompatible`] leaves for the next Steady.
struct Incompatible {
    thread_id: ThreadId,
    /// The holder's own socket, which only the test knows.
    holder: PathBuf,
    /// The socket and the spool that the registry has.
    files: [PathBuf; 2],
}

impl Incompatible {
    fn is_gone(&self) -> bool {
        let is_left = self.files.iter().any(|file| file.exists());
        !is_left && UnixStream::connect(&self.holder).is_err()
    }
}

/// Says "part0", and "part1" once [`leave_incompatible`] has stopped Steady.
fn says_in_two_parts(home: &Home) -> TurnSpec {
    let hold = HoldSpec {
        before_chunk: 1,
        until_exists: without_steady(home),
    };
    TurnSpec::new().with_action(Action::held_text_burst(2, "part", true, 0, hold))
}

/// The file that exists once the first Steady is gone.
fn without_steady(home: &Home) -> PathBuf {
    home.claude().with_file_name("without-steady")
}

/// Stops the Steady behind `thread`, waits until the holder has spooled `text`, and puts another
/// protocol version in its place.
fn leave_incompatible(
    home: &Home,
    thread: Follower,
    steady: RunningSteady,
    text: &str,
) -> Incompatible {
    let thread_id = thread.stop_with(steady);
    let [socket] = home.holder_sockets().try_into().unwrap();
    // The holder can have another file beside its spool for a moment.
    let id = HolderId::new(socket.file_stem().unwrap().to_str().unwrap()).unwrap();
    let paths = HolderPaths::from_dirs(&home.paths().runtime, &home.paths().state, &id);
    assert_eq!(paths.socket, socket);
    fs::write(without_steady(home), "").unwrap();
    wait_in_spool(&socket, text);
    let holder = home.claude().with_file_name("aside");
    fs::rename(&socket, &holder).unwrap();
    refuse_as_another_version(&socket);
    Incompatible {
        thread_id,
        holder,
        files: [socket, paths.spool],
    }
}

#[test]
fn an_incompatible_holder_is_drained_and_stopped_and_the_agent_goes_on() {
    let home = Home::new();
    let turn = says_in_two_parts(&home).with_action(Action::wait_for_interrupt());
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(turn));
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("part0");
    let left = leave_incompatible(&home, thread, steady, "part1");
    claude.script(&Scenario::claude().with_turn(says("Finished")));

    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, left.thread_id.clone());
    let items = thread.wait_for_turns(2);
    assert_eq!(outcomes(&items), [RESTARTED, COMPLETED]);
    assert_eq!(from_stead(&items), [CONTINUE]);
    assert_eq!(shape(&items)[2], "assistant: part0part1");
    assert!(left.is_gone());
    let launches = claude.launches();
    assert_eq!(
        session_after(&launches[1].1, "--resume"),
        session_after(&launches[0].1, "--session-id")
    );
}

#[test]
fn an_incompatible_holder_whose_turn_had_ended_is_stopped_without_a_word() {
    let home = Home::new();
    let turn = says_in_two_parts(&home);
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(turn));
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("part0");
    let left = leave_incompatible(&home, thread, steady, "\"type\":\"result\"");

    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, left.thread_id.clone());
    assert_eq!(outcomes(&thread.wait_for_turns(1)), [COMPLETED]);
    assert_eq!(thread.state(), ThreadState::Idle);
    assert!(left.is_gone());
    assert_eq!(claude.launches().len(), 1);
}

#[test]
fn an_incompatible_holder_that_was_being_stopped_is_still_drained() {
    let home = Home::new();
    let turn = says_in_two_parts(&home).with_action(Action::wait_for_interrupt());
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(turn));
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("part0");
    let left = leave_incompatible(&home, thread, steady, "part1");
    // A Steady that crashed after it had killed the holder leaves this.
    fs::remove_file(&left.files[0]).unwrap();
    kill_last_holder(&claude);
    let database = rusqlite::Connection::open(home.paths().database()).unwrap();
    let marked = "UPDATE holders SET state = '\"incompatible\"'";
    assert_eq!(database.execute(marked, []).unwrap(), 1);
    drop(database);
    claude.script(&Scenario::claude().with_turn(says("Finished")));

    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, left.thread_id.clone());
    let items = thread.wait_for_turns(2);
    assert_eq!(outcomes(&items), [RESTARTED, COMPLETED]);
    assert_eq!(shape(&items)[2], "assistant: part0part1");
    assert!(left.is_gone());
}

#[test]
fn an_incompatible_holder_whose_spool_cannot_be_read_is_lost() {
    let home = Home::new();
    let turn = says_in_two_parts(&home).with_action(Action::wait_for_interrupt());
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(turn));
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("part0");
    let left = leave_incompatible(&home, thread, steady, "part1");
    fs::write(&left.files[1], "not a spool").unwrap();
    claude.script(&Scenario::claude().with_turn(says("Finished")));

    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, left.thread_id.clone());
    let items = thread.wait_for_turns(2);
    assert_eq!(outcomes(&items), [LOST, COMPLETED]);
    assert!(left.is_gone());
}
