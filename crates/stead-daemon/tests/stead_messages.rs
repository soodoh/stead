//! Messages from Stead, through `stead-client` against a real Steady. No client can send one, so a
//! test's Steady makes the internal calls for `test_increment` requests.

mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::claude::{FakeClaude, Follower, outcomes, says, shape};
use common::pi::{FakePi, pi_scenario};
use common::{Home, outcome, wait_for};
use rusqlite::Connection;
use serde_json::json;
use stead_daemon::database::WriteTx;
use stead_daemon::profile::Profiles;
use stead_daemon::serve::Options;
use stead_daemon::session::{Requests, SteadyRequests};
use stead_daemon::threads::stead_messages::{self, SteadMessage, SteadMessageId};
use stead_fake_harness::{
    Action, ApprovalSpec, PiExtensionCompaction, Scenario, TurnResultSpec, TurnSpec,
};
use stead_protocol::Timestamp;
use stead_protocol::request::{
    Outcome, RequestBody, RequestError, ResponseBody, WithdrawalOutcome,
};
use stead_protocol::server::Principal;
use stead_protocol::thread::{THREAD_RECORD_KIND, ThreadOptions, ThreadParent, ThreadState};
use stead_protocol::thread_log::{
    ApprovalOptionId, HarnessRequestId, Item, ItemKind, MessageSender, SteadReason,
    SteadReasonKind, ThreadId, TurnOutcome,
};

const COMPLETED: TurnOutcome = TurnOutcome::Completed;
/// How each message from Stead starts, as the ticket has it.
const OPENING: &str = "[Stead] This is an automatic message, not from the user.";

type Call = Box<dyn FnOnce(&mut WriteTx<'_>, &Profiles, Timestamp) + Send>;

/// Answers what Steady answers, and makes the next [`Internal::call`] for a `test_increment`.
#[derive(Clone, Default)]
struct Internal {
    next: Arc<Mutex<Option<Call>>>,
}

impl Requests for Internal {
    fn check(
        &self,
        body: &RequestBody,
        profiles: &Profiles,
        project_path: Option<&str>,
    ) -> Option<RequestError> {
        SteadyRequests.check(body, profiles, project_path)
    }

    fn apply(
        &self,
        tx: &mut WriteTx<'_>,
        principal: Principal,
        body: RequestBody,
        profiles: &Profiles,
        repo: Option<&str>,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        if body == RequestBody::TestIncrement {
            let call = self.next.lock().unwrap().take().unwrap();
            call(tx, profiles, now);
            return Ok(Outcome::Result(ResponseBody::TestIncremented { count: 0 }));
        }
        SteadyRequests.apply(tx, principal, body, profiles, repo, now)
    }

    fn answer(
        &self,
        connection: &Connection,
        principal: Principal,
        body: RequestBody,
    ) -> rusqlite::Result<Outcome> {
        SteadyRequests.answer(connection, principal, body)
    }
}

impl Internal {
    fn options(&self, home: &Home) -> Options {
        Options {
            requests: Arc::new(self.clone()),
            ..home.options()
        }
    }

    /// Runs `call` in a transaction of the Steady behind `thread`, and returns what it returns.
    fn call<T: Send + 'static>(
        &self,
        thread: &Follower,
        call: impl FnOnce(&mut WriteTx<'_>, &Profiles, Timestamp) -> rusqlite::Result<T>
        + Send
        + 'static,
    ) -> T {
        let result = Arc::new(Mutex::new(None));
        let returned = Arc::clone(&result);
        *self.next.lock().unwrap() = Some(Box::new(move |tx, profiles, now| {
            *returned.lock().unwrap() = Some(call(tx, profiles, now).unwrap());
        }));
        let request = thread.client.request(RequestBody::TestIncrement);
        outcome(&thread.client, request);
        let returned = result.lock().unwrap().take();
        returned.unwrap()
    }

    fn queue(&self, thread: &Follower, reason: SteadReason, text: &str) -> SteadMessageId {
        let (thread_id, text) = (thread.thread_id.clone(), text.to_owned());
        self.call(thread, move |tx, profiles, now| {
            let reasons = vec![reason];
            let message = SteadMessage { reasons, text };
            stead_messages::queue(tx, &thread_id, message, profiles, now)
        })
    }

    fn queue_note(&self, thread: &Follower, reason: SteadReason, text: &str) -> SteadMessageId {
        let (thread_id, text) = (thread.thread_id.clone(), text.to_owned());
        self.call(thread, move |tx, _, _| {
            let reasons = vec![reason];
            let message = SteadMessage { reasons, text };
            stead_messages::queue_note(tx, &thread_id, message)
        })
    }

    fn withdraw(&self, thread: &Follower, id: SteadMessageId) -> bool {
        self.call(thread, move |tx, _, _| stead_messages::withdraw(tx, id))
    }
}

fn interrupted_turn() -> SteadReason {
    SteadReason {
        kind: SteadReasonKind::InterruptedTurn,
        threads: Vec::new(),
    }
}

fn lost_work() -> SteadReason {
    SteadReason {
        kind: SteadReasonKind::LostBackgroundWork,
        threads: vec![ThreadId::new("another")],
    }
}

fn from_stead(reasons: &[SteadReason]) -> Option<MessageSender> {
    Some(MessageSender::Stead {
        reasons: reasons.to_vec(),
    })
}

/// A Turn that asks for approval, which holds it open until [`approve`].
fn held_turn(text: &str) -> TurnSpec {
    TurnSpec::new()
        .with_action(Action::Approval(ApprovalSpec {
            request_id: Some("hold".to_owned()),
            tool_use_id: "toolu_hold".to_owned(),
            tool_name: "Bash".to_owned(),
            title: Some("Run ls".to_owned()),
            decision_reason: None,
            input: json!({ "command": "ls" }),
            permission_suggestions: Vec::new(),
            suppress_always_allow_rule: true,
            auto_mode_unchecked: false,
            options: Vec::new(),
            timeout_ms: Some(30_000),
        }))
        .with_action(Action::text([text]))
}

/// Lets a [`held_turn`] go on.
fn approve(thread: &Follower) {
    let items = thread.wait_until("the approval request", is_held);
    let option = items.iter().find_map(|item| match &item.kind {
        ItemKind::ApprovalRequest { options, .. } => Some(options[0].id.clone()),
        _ => None,
    });
    let request = thread.client.request(RequestBody::ApprovalAnswer {
        thread_id: thread.thread_id.clone(),
        request_id: HarnessRequestId::new("hold"),
        option_id: option.unwrap_or(ApprovalOptionId::new("allow")),
        message: None,
    });
    let answered = Outcome::Result(ResponseBody::ApprovalAnswered);
    assert_eq!(outcome(&thread.client, request), answered);
}

fn is_held(items: &[Item]) -> bool {
    let mut shown = shape(items).into_iter();
    shown.any(|item| item.starts_with("approval("))
}

/// Starts the Thread's first Turn, and waits until it is held open.
fn start_held(thread: &Follower) {
    thread.send("Start");
    thread.wait_until("the approval request", is_held);
}

/// The messages in the log that weren't taken back: each one's text and sender.
fn messages(items: &[Item]) -> Vec<(&str, Option<MessageSender>)> {
    let messages = items.iter().filter_map(|item| match &item.kind {
        ItemKind::UserMessage {
            text,
            withdrawn: false,
            sender,
            ..
        } => Some((text.as_str(), sender.clone())),
        _ => None,
    });
    messages.collect()
}

/// When the user last did something in the Thread, as its Environment index record says.
fn updated_at(home: &Home, thread_id: &ThreadId) -> String {
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let records = wait_for("the Environment index", || {
        while client.events().try_recv().is_ok() {}
        let (cursor, records) = client.environment_index(index)?;
        cursor.map(|_| records)
    });
    let record = records.get(THREAD_RECORD_KIND, thread_id.as_str()).unwrap();
    record["updated_at"].as_str().unwrap().to_owned()
}

#[test]
fn everything_from_stead_goes_out_as_one_message_after_the_ones_the_user_queued() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(held_turn("First done"))
        .with_turn(says("Second done"))
        .with_turn(says("Went on"));
    let claude = FakeClaude::install(&home, &scenario);
    let internal = Internal::default();
    let _steady = home.start(internal.options(&home));
    let thread = Follower::of_a_new_thread(&home);
    start_held(&thread);
    internal.queue(&thread, interrupted_turn(), "Continue where you left off.");
    thread.enqueue("Second");
    internal.queue(&thread, lost_work(), "The dev server stopped.");
    // What waits isn't in the conversation.
    assert_eq!(messages(&thread.items()), [("Start", None)]);

    approve(&thread);
    let items = thread.wait_for_turns(3);
    let text = format!("{OPENING}\n\nContinue where you left off.\n\nThe dev server stopped.");
    let sender = from_stead(&[interrupted_turn(), lost_work()]);
    assert_eq!(
        messages(&items),
        [("Start", None), ("Second", None), (&text, sender)]
    );
    assert_eq!(outcomes(&items), [COMPLETED; 3]);
    assert!(claude.received().contains(&text));
    assert_eq!(thread.state(), ThreadState::Idle);
}

#[test]
fn a_message_from_stead_goes_out_at_once_when_nothing_runs() {
    let home = Home::new();
    FakeClaude::install(&home, &Scenario::claude().with_turn(says("Went on")));
    let internal = Internal::default();
    let _steady = home.start(internal.options(&home));
    let thread = Follower::of_a_new_thread(&home);
    let id = internal.queue(&thread, interrupted_turn(), "Go on.");
    let items = thread.wait_for_turns(1);
    let text = format!("{OPENING}\n\nGo on.");
    let sender = from_stead(&[interrupted_turn()]);
    assert_eq!(messages(&items), [(text.as_str(), sender)]);
    assert!(
        !internal.withdraw(&thread, id),
        "it has been sent, so it is too late to take it back"
    );
}

#[test]
fn a_message_from_stead_can_be_taken_back_until_it_is_sent() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(held_turn("Done"))
        .with_turn(says("Went on"));
    FakeClaude::install(&home, &scenario);
    let internal = Internal::default();
    let _steady = home.start(internal.options(&home));
    let thread = Follower::of_a_new_thread(&home);
    start_held(&thread);
    let dropped = internal.queue(&thread, lost_work(), "Never mind.");
    internal.queue(&thread, interrupted_turn(), "Go on.");
    assert!(internal.withdraw(&thread, dropped));
    assert!(!internal.withdraw(&thread, dropped));

    approve(&thread);
    let items = thread.wait_for_turns(2);
    let text = format!("{OPENING}\n\nGo on.");
    let sender = from_stead(&[interrupted_turn()]);
    assert_eq!(messages(&items), [("Start", None), (&text, sender)]);
}

#[test]
fn a_message_from_stead_waits_across_a_restart_and_can_still_be_taken_back() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(held_turn("Done"))
        .with_turn(says("Went on"));
    FakeClaude::install(&home, &scenario);
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let thread = Follower::of_a_new_thread(&home);
    start_held(&thread);
    internal.queue(&thread, interrupted_turn(), "Go on.");
    let dropped = internal.queue(&thread, lost_work(), "Never mind.");

    let thread_id = thread.stop_with(steady);
    let _steady = home.start(internal.options(&home));
    let thread = Follower::follow(home.connect().0, thread_id);
    assert!(internal.withdraw(&thread, dropped));
    approve(&thread);
    let items = thread.wait_for_turns(2);
    let text = format!("{OPENING}\n\nGo on.");
    let sender = from_stead(&[interrupted_turn()]);
    assert_eq!(messages(&items), [("Start", None), (&text, sender)]);
    assert_eq!(outcomes(&items), [COMPLETED; 2]);
}

#[test]
fn a_message_from_stead_and_its_turn_are_not_something_the_user_did() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(says("Done"))
        .with_turn(says("Went on"))
        .with_turn(says("Sure"));
    FakeClaude::install(&home, &scenario);
    let internal = Internal::default();
    let _steady = home.start(internal.options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Start");
    thread.wait_for_turns(1);
    let before = updated_at(&home, &thread.thread_id);

    home.advance_clock(Duration::from_secs(120));
    internal.queue(&thread, interrupted_turn(), "Go on.");
    thread.wait_for_turns(2);
    assert_eq!(updated_at(&home, &thread.thread_id), before);
    assert_eq!(thread.thread().title, None);

    // The user's next message is.
    thread.send("Thanks");
    thread.wait_for_turns(3);
    assert_ne!(updated_at(&home, &thread.thread_id), before);
}

/// The agent never got it, and nobody sees that it is lost.
#[test]
fn a_message_from_stead_that_no_process_could_be_started_for_waits_for_the_user() {
    let home = Home::new();
    let internal = Internal::default();
    // There is no Claude to run.
    let _steady = home.start(internal.options(&home));
    let thread = Follower::of_a_new_thread(&home);
    internal.queue(&thread, interrupted_turn(), "Go on.");
    let items = thread.wait_until("the problem", |items| {
        shape(items).iter().any(|item| item.starts_with("notice: "))
    });
    assert_eq!(messages(&items), []);
    assert_eq!(thread.state(), ThreadState::Idle);

    let scenario = Scenario::claude()
        .with_turn(says("Sure"))
        .with_turn(says("Went on"));
    FakeClaude::install(&home, &scenario);
    thread.send("Try again");
    let items = thread.wait_for_turns(2);
    let text = format!("{OPENING}\n\nGo on.");
    let sender = from_stead(&[interrupted_turn()]);
    assert_eq!(messages(&items), [("Try again", None), (&text, sender)]);
    assert_eq!(outcomes(&items), [COMPLETED; 2]);
}

/// A pi whose extension compacts the context right when the first prompt after `after_turns` Turns
/// comes, until the returned file exists.
fn compacting_pi(home: &Home, turns: &[&str], after_turns: usize) -> (FakePi, PathBuf) {
    let done = home.claude().with_file_name("compacted");
    let mut scenario = pi_scenario(turns);
    scenario.pi.extension_compaction = Some(PiExtensionCompaction {
        after_turns,
        until_exists: done.clone(),
    });
    (FakePi::install(home, &scenario), done)
}

fn pi_thread(home: &Home) -> Follower {
    let options = ThreadOptions {
        profile: Some("pi".to_owned()),
        ..ThreadOptions::default()
    };
    Follower::of_a_new_thread_with(home.connect().0, Some(options))
}

/// Waits until pi has refused the message, and Steady has given it to the adapter again.
fn wait_for_refusal(home: &Home) {
    let database = home.paths().database();
    wait_for("the refusal", || {
        let connection = Connection::open(&database).unwrap();
        let held = "SELECT count(*) FROM outbox WHERE given AND bytes IS NULL";
        let held: i64 = connection.query_row(held, [], |row| row.get(0)).ok()?;
        (held > 0).then_some(())
    });
}

#[test]
fn a_message_pi_refuses_while_it_compacts_waits_and_is_in_the_conversation_once() {
    let home = Home::new();
    let (pi, compacted) = compacting_pi(&home, &["Done", "Went on"], 1);
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let thread = pi_thread(&home);
    thread.send("Start");
    thread.wait_for_turns(1);
    internal.queue(&thread, interrupted_turn(), "Go on.");
    wait_for_refusal(&home);
    assert_eq!(thread.state(), ThreadState::Working);

    // It waits over a restart too.
    let thread_id = thread.stop_with(steady);
    let _steady = home.start(internal.options(&home));
    let thread = Follower::follow(home.connect().0, thread_id);
    fs::write(&compacted, "").unwrap();
    let items = thread.wait_for_turns(2);
    let text = format!("{OPENING}\n\nGo on.");
    let sender = from_stead(&[interrupted_turn()]);
    assert_eq!(messages(&items), [("Start", None), (&text, sender)]);
    // Nothing else says that it was refused: not a failed Turn, and not a notice.
    let expected = [
        "user: Start",
        "started",
        "assistant: Done",
        "completed",
        &format!("user: {text}"),
        "started",
        "assistant: Went on",
        "completed",
    ];
    let shown = shape(&items);
    let shown = shown.iter().filter(|item| !item.starts_with("context: "));
    assert_eq!(shown.collect::<Vec<_>>(), expected);
    assert_eq!(pi.prompts(), ["Start", &text, &text]);
}

#[test]
fn a_message_from_the_user_that_pi_refuses_waits_too_and_can_be_taken_back() {
    let home = Home::new();
    let (pi, compacted) = compacting_pi(&home, &["Done"], 0);
    let _steady = home.start(Internal::default().options(&home));
    let thread = pi_thread(&home);
    let dropped = thread.send("Never mind");
    wait_for_refusal(&home);
    let withdrawn = RequestBody::ThreadMessageWithdraw {
        thread_id: thread.thread_id.clone(),
        item_id: dropped,
    };
    let request = thread.client.request(withdrawn);
    assert_eq!(
        outcome(&thread.client, request),
        Outcome::Result(ResponseBody::ThreadMessageWithdrawn {
            outcome: WithdrawalOutcome::Withdrawn
        })
    );
    thread.send("Start");
    wait_for_refusal(&home);
    fs::write(&compacted, "").unwrap();
    let items = thread.wait_for_turns(1);
    assert_eq!(messages(&items), [("Start", None)]);
    assert_eq!(pi.prompts(), ["Never mind", "Start"]);
}

/// Stop takes back what the agent hasn't read. That goes into the user's queue, but not what is from
/// Stead.
#[test]
fn a_message_from_stead_that_a_stop_takes_back_stays_one_and_waits_for_the_user() {
    let home = Home::new();
    let (_pi, compacted) = compacting_pi(&home, &["Done", "Went on"], 0);
    let internal = Internal::default();
    let _steady = home.start(internal.options(&home));
    let thread = pi_thread(&home);
    internal.queue(&thread, lost_work(), "Go on.");
    wait_for_refusal(&home);
    let request = thread.client.request(RequestBody::ThreadStop {
        thread_id: thread.thread_id.clone(),
    });
    let stopped = Outcome::Result(ResponseBody::ThreadStopRequested);
    assert_eq!(outcome(&thread.client, request), stopped);
    thread.wait_until("the end of the message", |items| messages(items).is_empty());
    fs::write(&compacted, "").unwrap();
    wait_for("the Thread to stop", || {
        (thread.state() == ThreadState::Idle).then_some(())
    });

    thread.send("Start");
    let items = thread.wait_for_turns(2);
    let text = format!("{OPENING}\n\nGo on.");
    let sender = from_stead(&[lost_work()]);
    assert_eq!(messages(&items), [("Start", None), (&text, sender)]);
}

/// A Stop on a Thread also ends what the Threads it launched do, along with their processes.
#[test]
fn a_message_from_stead_that_a_stop_from_above_leaves_unread_waits_for_the_user() {
    let home = Home::new();
    let (pi, compacted) = compacting_pi(&home, &["Done", "Went on"], 0);
    // It goes on for a while after it is asked to end.
    let program = home.claude().with_file_name("pi");
    let script = fs::read_to_string(&program).unwrap();
    fs::write(&program, script.replace("exec ", "trap '' TERM\nexec ")).unwrap();
    let internal = Internal::default();
    let _steady = home.start(internal.options(&home));
    let parent = Follower::of_a_new_thread(&home);
    let child = pi_thread(&home);
    let by_parent = ThreadParent::Delegated {
        thread_id: parent.thread_id.clone(),
    };
    let child_id = child.thread_id.clone();
    internal.call(&child, move |tx, _, _| {
        let by_parent = serde_json::to_string(&by_parent).unwrap();
        tx.execute(
            "UPDATE threads SET parent = ?2 WHERE id = ?1",
            [child_id.as_str(), &by_parent],
        )
    });
    internal.queue(&child, lost_work(), "Go on.");
    wait_for_refusal(&home);

    let request = parent.client.request(RequestBody::ThreadStop {
        thread_id: parent.thread_id.clone(),
    });
    let stopped = Outcome::Result(ResponseBody::ThreadStopRequested);
    assert_eq!(outcome(&parent.client, request), stopped);
    child.wait_until("the end of the message", |items| messages(items).is_empty());
    // pi takes messages again before it ends, but mustn't get that one.
    fs::write(&compacted, "").unwrap();
    wait_for("the end of the process", || {
        home.holder_sockets().is_empty().then_some(())
    });
    let text = format!("{OPENING}\n\nGo on.");
    assert_eq!(pi.prompts(), [text.as_str()]);
    assert_eq!(messages(&child.items()), []);

    child.send("Start");
    let items = child.wait_for_turns(2);
    let sender = from_stead(&[lost_work()]);
    assert_eq!(messages(&items), [("Start", None), (&text, sender)]);
}

#[test]
fn a_passive_note_waits_without_starting_a_turn_and_attaches_to_the_next_message() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("Got it")));
    let internal = Internal::default();
    let _steady = home.start(internal.options(&home));
    let thread = Follower::of_a_new_thread(&home);

    // Queue a passive note on an idle Thread -> must NOT launch or start a Turn.
    internal.queue_note(&thread, lost_work(), "The dev server stopped.");
    assert_eq!(thread.state(), ThreadState::Idle);
    assert!(claude.launches().is_empty());
    assert!(messages(&thread.items()).is_empty());

    // Sending a user message delivers the passive note in the same Turn, clearly marked as Stead.
    thread.send("Hello");
    let items = thread.wait_for_turns(1);
    assert_eq!(outcomes(&items), [COMPLETED]);
    let note_text = format!("{OPENING}\n\nThe dev server stopped.");
    let sender = from_stead(&[lost_work()]);
    assert_eq!(
        messages(&items),
        [(note_text.as_str(), sender), ("Hello", None)]
    );
    let received = claude.received();
    let expected_prompt = format!("{note_text}\n\n[Stead] The user's message follows:\n\nHello");
    assert!(
        received.iter().any(|entry| entry == &expected_prompt),
        "expected combined prompt with Stead boundary, got {received:?}"
    );
}

#[test]
fn a_passive_note_survives_message_withdrawal_and_interrupted_turn_forget() {
    // 1. Withdrawing a refused message puts its attached passive note back for the next message.
    {
        let home = Home::new();
        let (_pi, compacted) = compacting_pi(&home, &["Done"], 0);
        let internal = Internal::default();
        let _steady = home.start(internal.options(&home));
        let thread = pi_thread(&home);
        internal.queue_note(&thread, lost_work(), "The watcher stopped.");
        let dropped = thread.send("Never mind");
        wait_for_refusal(&home);

        let withdrawn = RequestBody::ThreadMessageWithdraw {
            thread_id: thread.thread_id.clone(),
            item_id: dropped,
        };
        assert_eq!(
            outcome(&thread.client, thread.client.request(withdrawn)),
            Outcome::Result(ResponseBody::ThreadMessageWithdrawn {
                outcome: WithdrawalOutcome::Withdrawn
            })
        );
        thread.send("Try again");
        wait_for_refusal(&home);
        fs::write(&compacted, "").unwrap();
        let items = thread.wait_for_turns(1);
        let note_text = format!("{OPENING}\n\nThe watcher stopped.");
        assert_eq!(
            messages(&items),
            [
                (note_text.as_str(), from_stead(&[lost_work()])),
                ("Try again", None),
            ]
        );
    }

    // 2. Interrupting a Turn forgets `InterruptedTurn` without dropping a passive note.
    {
        let home = Home::new();
        let scenario = Scenario::claude()
            .with_turn(
                TurnSpec::new()
                    .with_action(Action::text(["Working"]))
                    .with_action(Action::wait_for_interrupt()),
            )
            .with_turn(says("After interrupt"));
        FakeClaude::install(&home, &scenario);
        let internal = Internal::default();
        let _steady = home.start(internal.options(&home));
        let thread = Follower::of_a_new_thread(&home);
        thread.send("Start");
        thread.wait_for_text("Working");
        internal.queue(&thread, interrupted_turn(), "Continue where you left off");
        internal.queue_note(&thread, lost_work(), "The command stopped.");

        thread.interrupt();
        thread.wait_for_turns(1);
        // `InterruptedTurn` was forgotten, and the passive note does not start a Turn on its own.
        assert_eq!(thread.state(), ThreadState::Interrupted);

        thread.send("Next");
        let items = thread.wait_for_turns(2);
        let note_text = format!("{OPENING}\n\nThe command stopped.");
        assert_eq!(
            messages(&items),
            [
                ("Start", None),
                (note_text.as_str(), from_stead(&[lost_work()])),
                ("Next", None),
            ]
        );
    }
}

#[test]
fn a_passive_note_rides_along_with_usage_limit_resumes_and_handoff_without_duplication() {
    // 1. Non-user sender (`ThreadResumeNow`): passive note rides in the single Stead message.
    {
        let home = Home::new();
        let reset_at_secs = (home.now().unix_millis() / 1000) + 300;
        let scenario = Scenario::claude()
            .with_turn(
                TurnSpec::new()
                    .with_action(Action::usage_limit(Some("five_hour"), Some(reset_at_secs)))
                    .with_result(TurnResultSpec::failed("hit limit")),
            )
            .with_turn(says("Resumed"));
        let claude = FakeClaude::install(&home, &scenario);
        let internal = Internal::default();
        let _steady = home.start(internal.options(&home));
        let thread = Follower::of_a_new_thread(&home);

        thread.send("Start");
        thread.wait_for_turns(1);
        wait_for("waiting_for_reset", || {
            (thread.state() == ThreadState::WaitingForReset).then_some(())
        });

        internal.queue_note(&thread, lost_work(), "The watcher stopped.");
        assert_eq!(thread.state(), ThreadState::WaitingForReset);

        let req = thread.client.request(RequestBody::ThreadResumeNow {
            thread_id: thread.thread_id.clone(),
        });
        assert_eq!(
            outcome(&thread.client, req),
            Outcome::Result(ResponseBody::ThreadResumed)
        );
        let items = thread.wait_for_turns(2);
        let expected_text =
            format!("{OPENING}\n\nContinue from where you left off.\n\nThe watcher stopped.");
        let expected_sender = from_stead(&[
            SteadReason {
                kind: SteadReasonKind::UsageLimitReset,
                threads: Vec::new(),
            },
            lost_work(),
        ]);
        assert_eq!(
            messages(&items),
            [("Start", None), (expected_text.as_str(), expected_sender)]
        );
        let received = claude.received();
        assert!(
            received.iter().any(|entry| entry == &expected_text),
            "expected resume_now prompt to include passive note, got {received:?}"
        );
    }

    // 2. Non-user sender (`ThreadResumeAtReset` scheduled probe): survives a usage-limit refusal
    //    on the first probe and rides along with the successful retry.
    {
        let home = Home::new();
        let reset_at_secs = (home.now().unix_millis() / 1000) + 60;
        let scenario = Scenario::claude()
            .with_turn(
                TurnSpec::new()
                    .with_action(Action::usage_limit(Some("five_hour"), Some(reset_at_secs)))
                    .with_result(TurnResultSpec::failed("hit limit")),
            )
            // First scheduled probe is refused by the usage limit again (with no future reset).
            .with_turn(
                TurnSpec::new()
                    .with_action(Action::usage_limit(Some("five_hour"), None))
                    .with_result(TurnResultSpec::failed("still limited")),
            )
            // Retry after 2 minutes succeeds.
            .with_turn(says("Back online"));
        let claude = FakeClaude::install(&home, &scenario);
        let internal = Internal::default();
        let _steady = home.start(internal.options(&home));
        let thread = Follower::of_a_new_thread(&home);

        thread.send("Start");
        thread.wait_for_turns(1);
        wait_for("waiting_for_reset", || {
            (thread.state() == ThreadState::WaitingForReset).then_some(())
        });

        internal.queue_note(&thread, lost_work(), "The tail command stopped.");
        let req = thread.client.request(RequestBody::ThreadResumeAtReset {
            thread_id: thread.thread_id.clone(),
        });
        assert!(matches!(
            outcome(&thread.client, req),
            Outcome::Result(ResponseBody::ThreadResumeScheduled { .. })
        ));

        // Advance past the initial reset (60s): first probe fires and is refused -> retry 1 is
        // scheduled in 2 minutes. Wait until retry 1 is published before advancing the clock.
        let (index_client, _) = home.connect();
        let index_sub = index_client.subscribe_environment_index();
        home.advance_clock(Duration::from_secs(65));
        wait_for(
            "first scheduled probe refused and retry 1 scheduled",
            || {
                while index_client.events().try_recv().is_ok() {}
                let (_, records) = index_client.environment_index(index_sub)?;
                let rec = records.get(THREAD_RECORD_KIND, thread.thread_id.as_str())?;
                (rec["usage_limit_resume"]["retry"] == 1).then_some(())
            },
        );
        // Advance past the first 2-minute retry backoff: retry fires and succeeds.
        home.advance_clock(Duration::from_secs(125));
        let items = thread.wait_for_turns(2);
        let expected_text = format!(
            "{OPENING}\n\nThe usage limit has reset. Continue from where you left off.\n\n\
             The tail command stopped."
        );
        let expected_sender = from_stead(&[
            SteadReason {
                kind: SteadReasonKind::UsageLimitReset,
                threads: Vec::new(),
            },
            lost_work(),
        ]);
        assert_eq!(
            messages(&items),
            [("Start", None), (expected_text.as_str(), expected_sender)]
        );
        let received = claude.received();
        assert_eq!(
            received.last().map(String::as_str),
            Some(expected_text.as_str()),
            "expected successful scheduled retry prompt to carry passive note, got {received:?}"
        );
    }

    // 3. Handoff session with a waiting passive note does NOT duplicate the note into the digest.
    {
        let home = Home::new();
        let claude = FakeClaude::install(
            &home,
            &Scenario::claude()
                .with_turn(says("First"))
                .with_turn(says("Second")),
        );
        let second_home = home.root().join("second-claude-home");
        fs::create_dir_all(&second_home).unwrap();
        home.configure(&format!(
            "[profiles.claude]\nharness = \"claude\"\ncommand = \"{}\"\n\
             [profiles.other]\nharness = \"claude\"\ncommand = \"{}\"\n\
             env = {{ CLAUDE_CONFIG_DIR = \"{}\" }}\n",
            home.claude().display(),
            home.claude().display(),
            second_home.display(),
        ));
        let internal = Internal::default();
        let _steady = home.start(internal.options(&home));
        let thread = Follower::of_a_new_thread(&home);

        thread.send("First message");
        thread.wait_for_turns(1);

        // Cross-key profile switch starts a Handoff session, and a passive note waits for the
        // next message.
        let req = thread.client.request(RequestBody::ThreadSetOptions {
            thread_id: thread.thread_id.clone(),
            options: ThreadOptions {
                profile: Some("other".to_owned()),
                ..ThreadOptions::default()
            },
            on_background_work: None,
        });
        assert!(matches!(
            outcome(&thread.client, req),
            Outcome::Result(ResponseBody::ThreadOptionsSet { .. })
        ));
        wait_for("old process ended for handoff", || {
            home.holder_sockets().is_empty().then_some(())
        });

        internal.queue_note(&thread, lost_work(), "UNIQUE_BG_NOTE_MARKER");
        thread.send("Second message");
        thread.wait_for_turns(2);

        let received = claude.received();
        let second_prompt = received.last().expect("second prompt");
        assert_eq!(
            second_prompt.matches("UNIQUE_BG_NOTE_MARKER").count(),
            1,
            "passive note must appear once in Handoff prompt, never duplicated in digest: {second_prompt}"
        );
    }
}
