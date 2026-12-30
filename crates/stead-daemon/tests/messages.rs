//! Messages to a Thread that works, through `stead-client` against a real Steady: steering, the
//! queue, taking a message back, `thread_interrupt_and_send` and Stop.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::claude::{FakeClaude, Follower, outcomes, says, shape};
use common::{Home, PATIENCE, outcome, wait_for, write_script};
use rusqlite::Connection;
use serde_json::{Value, json};
use stead_daemon::database::WriteTx;
use stead_daemon::profile::Profiles;
use stead_daemon::serve::Options;
use stead_daemon::session::{Requests, SteadyRequests};
use stead_fake_harness::{Action, ApprovalSpec, Scenario, TurnSpec};
use stead_holder::client::HolderClient;
use stead_holder::protocol::{HolderMessage, Signal};
use stead_holder::spool::Record;
use stead_protocol::Timestamp;
use stead_protocol::request::{
    ErrorCode, FollowUp, MAX_MESSAGE_LEN, Outcome, RequestBody, RequestError, ResponseBody,
    WithdrawalOutcome,
};
use stead_protocol::server::Principal;
use stead_protocol::thread::{
    THREAD_QUEUE_RECORD_KIND, THREAD_RECORD_KIND, ThreadOptions, ThreadQueue, ThreadState,
};
use stead_protocol::thread_log::{
    ApprovalOptionId, HarnessRequestId, InterruptReason, Item, ItemId, ItemKind, ThreadId, TurnId,
    TurnOutcome,
};

fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

/// A Turn that asks for approval, which holds it open until [`approve`], and then reads what it was
/// steered with.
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
        .with_action(Action::ConsumeSteers)
        .with_action(Action::text([text]))
}

fn ask(thread: &Follower, body: RequestBody) -> Result<ResponseBody, RequestError> {
    let request = thread.client.request(body);
    match outcome(&thread.client, request) {
        Outcome::Result(result) => Ok(result),
        Outcome::Error(error) => Err(error),
    }
}

/// Lets a [`held_turn`] go on.
fn approve(thread: &Follower) {
    let items = thread.items();
    let option = items.iter().find_map(|item| match &item.kind {
        ItemKind::ApprovalRequest { options, .. } if item.resolution.is_none() => {
            Some(options[0].id.clone())
        }
        _ => None,
    });
    let answered = ask(
        thread,
        RequestBody::ApprovalAnswer {
            thread_id: thread.thread_id.clone(),
            request_id: HarnessRequestId::new("hold"),
            option_id: option.unwrap_or(ApprovalOptionId::new("allow")),
            message: None,
        },
    );
    assert_eq!(answered, Ok(ResponseBody::ApprovalAnswered));
}

/// Starts the Thread's first Turn, and waits until it is held open.
fn start_held(thread: &Follower) {
    thread.send("Start");
    thread.wait_until("the approval request", |items| {
        shape(items)
            .iter()
            .any(|item| item.starts_with("approval("))
    });
}

/// Sends a message, and returns its id and whether it was queued.
fn send(thread: &Follower, text: &str, follow_up: Option<FollowUp>) -> (ItemId, bool) {
    let sent = ask(
        thread,
        RequestBody::ThreadSend {
            thread_id: thread.thread_id.clone(),
            text: text.to_owned(),
            follow_up,
            attachments: Vec::new(),
        },
    );
    match sent {
        Ok(ResponseBody::ThreadSent { item_id, queued }) => (item_id, queued),
        other => panic!("the message wasn't accepted: {other:?}"),
    }
}

fn enqueue(thread: &Follower, text: &str) -> ItemId {
    let (id, queued) = send(thread, text, Some(FollowUp::Queue));
    assert!(queued, "{text}");
    id
}

fn withdraw(thread: &Follower, item_id: &ItemId) -> Result<WithdrawalOutcome, ErrorCode> {
    let body = RequestBody::ThreadMessageWithdraw {
        thread_id: thread.thread_id.clone(),
        item_id: item_id.clone(),
    };
    match ask(thread, body) {
        Ok(ResponseBody::ThreadMessageWithdrawn { outcome }) => Ok(outcome),
        Ok(other) => panic!("not the end of a withdrawal: {other:?}"),
        Err(error) => Err(error.code),
    }
}

/// A Thread's queue, as a client that has just connected sees it.
fn queue(home: &Home, thread_id: &ThreadId) -> Option<ThreadQueue> {
    index_record(home, THREAD_QUEUE_RECORD_KIND, thread_id)
        .map(|queue| serde_json::from_value(queue).unwrap())
}

fn index_record(home: &Home, kind: &str, thread_id: &ThreadId) -> Option<Value> {
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let records = wait_for("the Environment index", || {
        while client.events().try_recv().is_ok() {}
        let (cursor, records) = client.environment_index(index)?;
        cursor.map(|_| records)
    });
    records.get(kind, thread_id.as_str()).cloned()
}

fn queued_texts(home: &Home, thread_id: &ThreadId) -> Vec<String> {
    let messages = queue(home, thread_id).unwrap_or_default().messages;
    messages.into_iter().map(|message| message.text).collect()
}

/// The user's messages in the log, in order.
fn messages(items: &[Item]) -> Vec<&str> {
    let messages = items.iter().filter_map(|item| match &item.kind {
        ItemKind::UserMessage { text, .. } => Some(text.as_str()),
        _ => None,
    });
    messages.collect()
}

fn item<'a>(items: &'a [Item], id: &ItemId) -> &'a Item {
    items.iter().find(|item| item.id == *id).unwrap()
}

/// The ids of the Turns, in order.
fn turns(items: &[Item]) -> Vec<TurnId> {
    let started = items
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::TurnStarted { .. }));
    started.map(|item| item.turn_id.clone().unwrap()).collect()
}

const COMPLETED: TurnOutcome = TurnOutcome::Completed;
const INTERRUPTED: TurnOutcome = TurnOutcome::Interrupted {
    reason: InterruptReason::User,
};

#[test]
fn a_follow_up_steers_the_turn_and_is_unread_until_the_agent_takes_it() {
    let home = Home::new();
    FakeClaude::install(&home, &Scenario::claude().with_turn(held_turn("Done")));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    start_held(&thread);

    let (steer, queued) = send(&thread, "Also the docs", None);
    assert!(!queued);
    let items = thread.wait_until("the steer", |items| messages(items).len() == 2);
    // Sent, but unread.
    assert_eq!(item(&items, &steer).turn_id, None);

    approve(&thread);
    let items = thread.wait_for_turns(1);
    // Read, in the Turn that was running.
    let [turn] = turns(&items).try_into().unwrap();
    assert_eq!(item(&items, &steer).turn_id, Some(turn));
    assert_eq!(outcomes(&items), [COMPLETED]);
    assert_eq!(thread.state(), ThreadState::Idle);
}

#[test]
fn queued_messages_go_out_one_by_one_as_turns_end_and_survive_a_restart() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(held_turn("First done"))
        .with_turn(says("Second done"))
        .with_turn(says("Third done"));
    FakeClaude::install(&home, &scenario);
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    start_held(&thread);
    let second = enqueue(&thread, "Second");
    let third = enqueue(&thread, "Third");

    let queued = queue(&home, &thread.thread_id).unwrap();
    let ids: Vec<&ItemId> = queued.messages.iter().map(|message| &message.id).collect();
    assert_eq!(ids, [&second, &third]);
    assert!(!queued.held);
    // What Steady still holds isn't in the conversation.
    assert_eq!(messages(&thread.items()), ["Start"]);

    let thread_id = thread.stop_with(steady);
    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id);
    assert_eq!(queued_texts(&home, &thread.thread_id), ["Second", "Third"]);
    thread.wait_until("the log", |items| !items.is_empty());
    approve(&thread);

    let items = thread.wait_for_turns(3);
    assert_eq!(outcomes(&items), [COMPLETED; 3]);
    assert_eq!(messages(&items), ["Start", "Second", "Third"]);
    let turns = turns(&items);
    assert_eq!(item(&items, &second).turn_id.as_ref(), Some(&turns[1]));
    assert_eq!(item(&items, &third).turn_id.as_ref(), Some(&turns[2]));
    assert_eq!(queue(&home, &thread.thread_id), None);
    assert_eq!(thread.state(), ThreadState::Idle);
}

#[test]
fn a_setting_queues_follow_ups_and_a_message_can_ask_for_the_other_way() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(held_turn("Done"))
        .with_turn(says("And that"));
    FakeClaude::install(&home, &scenario);
    fs::create_dir_all(home.paths().settings().parent().unwrap()).unwrap();
    fs::write(home.paths().settings(), "threads.follow_up = \"queue\"\n").unwrap();
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    start_held(&thread);
    assert!(send(&thread, "Later", None).1);
    let (steer, queued) = send(&thread, "Now", Some(FollowUp::Steer));
    assert!(!queued);

    approve(&thread);
    let items = thread.wait_for_turns(2);
    assert_eq!(messages(&items), ["Start", "Now", "Later"]);
    let turns = turns(&items);
    assert_eq!(item(&items, &steer).turn_id.as_ref(), Some(&turns[0]));
}

#[test]
fn queued_messages_can_be_edited_cancelled_and_moved() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(held_turn("One"))
        .with_turn(says("Two"))
        .with_turn(says("Three"));
    FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    start_held(&thread);
    let [a, b, c] = ["A", "B", "C"].map(|text| enqueue(&thread, text));
    let thread_id = || thread.thread_id.clone();
    let edit = |item_id: &ItemId, text: &str| {
        ask(
            &thread,
            RequestBody::ThreadQueueEdit {
                thread_id: thread_id(),
                item_id: item_id.clone(),
                text: text.to_owned(),
                attachments: None,
            },
        )
    };
    let cancel = |item_id: &ItemId| {
        let item_id = item_id.clone();
        ask(
            &thread,
            RequestBody::ThreadQueueCancel {
                thread_id: thread_id(),
                item_id,
            },
        )
    };
    let move_before = |item_id: &ItemId, before: Option<&ItemId>| {
        ask(
            &thread,
            RequestBody::ThreadQueueMove {
                thread_id: thread_id(),
                item_id: item_id.clone(),
                before: before.cloned(),
            },
        )
    };

    assert_eq!(edit(&b, "B, again"), Ok(ResponseBody::ThreadQueueEdited));
    assert_eq!(
        move_before(&c, Some(&a)),
        Ok(ResponseBody::ThreadQueueMoved)
    );
    assert_eq!(queued_texts(&home, &thread_id()), ["C", "A", "B, again"]);
    assert_eq!(move_before(&c, None), Ok(ResponseBody::ThreadQueueMoved));
    assert_eq!(
        move_before(&a, Some(&a)),
        Ok(ResponseBody::ThreadQueueMoved)
    );
    assert_eq!(queued_texts(&home, &thread_id()), ["A", "B, again", "C"]);
    assert_eq!(cancel(&a), Ok(ResponseBody::ThreadQueueCancelled));

    // It is gone now, and nothing about the others has changed.
    let gone = ErrorCode::UnknownQueuedMessage;
    assert_eq!(cancel(&a).unwrap_err().code, gone);
    assert_eq!(edit(&a, "A").unwrap_err().code, gone);
    assert_eq!(move_before(&b, Some(&a)).unwrap_err().code, gone);
    assert_eq!(edit(&b, " ").unwrap_err().code, ErrorCode::InvalidMessage);
    let missing = RequestBody::ThreadQueueCancel {
        thread_id: ThreadId::new("missing"),
        item_id: b.clone(),
    };
    let unknown = ask(&thread, missing).unwrap_err().code;
    assert_eq!(unknown, ErrorCode::UnknownThread);
    assert_eq!(queued_texts(&home, &thread_id()), ["B, again", "C"]);

    approve(&thread);
    let items = thread.wait_for_turns(3);
    assert_eq!(messages(&items), ["Start", "B, again", "C"]);
    assert_eq!(cancel(&b).unwrap_err().code, gone);
}

#[test]
fn a_queue_takes_no_more_than_clients_can_be_told_of() {
    let home = Home::new();
    FakeClaude::install(&home, &Scenario::claude().with_turn(held_turn("Done")));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    start_held(&thread);
    // JSON escapes each of these to six bytes.
    let long = "\u{1}".repeat(MAX_MESSAGE_LEN);
    enqueue(&thread, &long);
    let body = RequestBody::ThreadSend {
        thread_id: thread.thread_id.clone(),
        text: long.clone(),
        follow_up: Some(FollowUp::Queue),
        attachments: Vec::new(),
    };
    assert_eq!(ask(&thread, body).unwrap_err().code, ErrorCode::QueueFull);
    assert_eq!(queued_texts(&home, &thread.thread_id), [long]);
}

#[test]
fn a_message_is_refused_while_the_agent_waits_for_an_answer() {
    let home = Home::new();
    let asks = TurnSpec::new()
        .with_action(Action::Question {
            request_id: Some("q-1".to_owned()),
            tool_use_id: "toolu_ask".to_owned(),
            questions: vec![json!({
                "header": "Target",
                "question": "Which environment?",
                "multiSelect": false,
                "options": [{ "label": "Dev" }, { "label": "Prod" }],
            })],
            timeout_ms: Some(30_000),
        })
        .with_action(Action::ConsumeSteers)
        .with_action(Action::text(["Fine"]));
    let scenario = Scenario::claude()
        .with_turn(asks)
        .with_turn(says("After that"));
    FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Deploy");
    thread.wait_until("the question", |items| {
        shape(items)
            .iter()
            .any(|item| item.starts_with("question("))
    });

    let steer = RequestBody::ThreadSend {
        thread_id: thread.thread_id.clone(),
        text: "Prod".to_owned(),
        follow_up: None,
        attachments: Vec::new(),
    };
    let refused = ask(&thread, steer.clone()).unwrap_err();
    assert_eq!(refused.code, ErrorCode::QuestionPending);
    assert_eq!(messages(&thread.items()), ["Deploy"]);
    // It can still wait for the end of the Turn, and can't jump the question then either.
    let queued = enqueue(&thread, "And tell me");
    let send_now = RequestBody::ThreadQueueSendNow {
        thread_id: thread.thread_id.clone(),
        item_id: queued,
    };
    let refused = ask(&thread, send_now).unwrap_err();
    assert_eq!(refused.code, ErrorCode::QuestionPending);

    let dismiss = RequestBody::QuestionDismiss {
        thread_id: thread.thread_id.clone(),
        request_id: HarnessRequestId::new("q-1"),
    };
    assert_eq!(ask(&thread, dismiss), Ok(ResponseBody::QuestionDismissed));
    let items = thread.wait_for_turns(2);
    assert_eq!(messages(&items), ["Deploy", "And tell me"]);
}

#[test]
fn an_unread_steer_can_be_taken_back_and_a_read_one_cannot() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(held_turn("Done"))
        .with_turn(says("Again"));
    let claude = FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    start_held(&thread);
    let (kept, _) = send(&thread, "Keep this", None);
    let (dropped, _) = send(&thread, "Drop this", None);
    wait_for("both steers", || claude.was_sent("Drop this").then_some(()));

    assert_eq!(
        withdraw(&thread, &dropped),
        Ok(WithdrawalOutcome::Withdrawn)
    );
    // Another Device's request finds it withdrawn too.
    assert_eq!(
        withdraw(&thread, &dropped),
        Ok(WithdrawalOutcome::Withdrawn)
    );
    approve(&thread);
    let items = thread.wait_for_turns(1);
    let ItemKind::UserMessage { withdrawn, .. } = item(&items, &dropped).kind else {
        panic!("not a message");
    };
    assert!(withdrawn);
    assert_eq!(item(&items, &dropped).turn_id, None);
    assert_eq!(item(&items, &kept).turn_id, Some(turns(&items)[0].clone()));
    assert_eq!(withdraw(&thread, &kept), Ok(WithdrawalOutcome::AlreadyRead));
    let unknown = withdraw(&thread, &ItemId::new("missing"));
    assert_eq!(unknown, Err(ErrorCode::UnknownMessage));

    // The Thread doesn't wait for the message any more.
    assert_eq!(thread.state(), ThreadState::Idle);
    thread.send("Again");
    assert_eq!(outcomes(&thread.wait_for_turns(2)), [COMPLETED; 2]);
}

#[test]
fn interrupt_and_send_answers_the_unread_steer_as_well() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(held_turn("Never said"))
        .with_turn(says("To the steer"))
        .with_turn(says("To the message"));
    let claude = FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    start_held(&thread);
    let (steer, _) = send(&thread, "Steer", None);
    wait_for("the steer", || claude.was_sent("Steer").then_some(()));
    let sent = ask(
        &thread,
        RequestBody::ThreadInterruptAndSend {
            thread_id: thread.thread_id.clone(),
            text: "Do this instead".to_owned(),
            attachments: Vec::new(),
        },
    );
    let Ok(ResponseBody::ThreadSent {
        item_id,
        queued: false,
    }) = sent
    else {
        panic!("the message wasn't sent: {sent:?}");
    };

    let items = thread.wait_for_turns(3);
    assert_eq!(outcomes(&items), [INTERRUPTED, COMPLETED, COMPLETED]);
    let turns = turns(&items);
    assert_eq!(item(&items, &steer).turn_id.as_ref(), Some(&turns[1]));
    assert_eq!(item(&items, &item_id).turn_id.as_ref(), Some(&turns[2]));
}

#[test]
fn a_queued_message_sent_now_steers() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(held_turn("Done"))
        .with_turn(says("Then this"));
    FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    start_held(&thread);
    enqueue(&thread, "Waits");
    let urgent = enqueue(&thread, "Urgent");
    let sent = ask(
        &thread,
        RequestBody::ThreadQueueSendNow {
            thread_id: thread.thread_id.clone(),
            item_id: urgent.clone(),
        },
    );
    let expected = ResponseBody::ThreadSent {
        item_id: urgent.clone(),
        queued: false,
    };
    assert_eq!(sent, Ok(expected));
    assert_eq!(queued_texts(&home, &thread.thread_id), ["Waits"]);
    approve(&thread);
    let items = thread.wait_for_turns(2);
    assert_eq!(messages(&items), ["Start", "Urgent", "Waits"]);
    assert_eq!(
        item(&items, &urgent).turn_id,
        Some(turns(&items)[0].clone())
    );
}

#[test]
fn a_withdrawal_goes_on_with_the_next_steady() {
    let home = Home::new();
    // Claude takes what it is sent, and says nothing about the withdrawal.
    let stdin = home.paths().state.join("silent-stdin");
    fs::create_dir_all(home.paths().state).unwrap();
    home.install(&format!(
        r#"
while IFS= read -r line; do
    printf '%s\n' "$line" >> "{stdin}"
    id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
    uuid=$(printf '%s' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
    case "$line" in
        *'"subtype":"initialize"'*)
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"claude_code_version":"2.1.348","commands":[],"models":[]}}}}}}\n' "$id";;
        *'"subtype":"get_settings"'*)
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"applied":{{"model":"claude-haiku-5-5","effort":"high"}}}}}}}}\n' "$id";;
        *Start*)
            printf '{{"type":"user","uuid":"%s","isReplay":true,"session_id":"s","message":{{"role":"user","content":[]}}}}\n' "$uuid";;
    esac
done
"#,
        stdin = stdin.display(),
    ));
    let was_sent = |text: &str| {
        let sent = fs::read_to_string(&stdin).unwrap_or_default();
        sent.contains(text).then_some(())
    };
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Start");
    thread.wait_until("the Turn", |items| turns(items).len() == 1);
    let (steer, queued) = send(&thread, "Take this back", None);
    assert!(!queued);
    wait_for("the steer", || was_sent("Take this back"));
    let request = thread.client.request(RequestBody::ThreadMessageWithdraw {
        thread_id: thread.thread_id.clone(),
        item_id: steer.clone(),
    });
    wait_for("the withdrawal", || was_sent("cancel_async_message"));

    // The client asks the next Steady by itself, which finds the withdrawal still open.
    drop(steady);
    let _steady = home.start(options(&home));
    end_holders(&home);
    let withdrawn = ResponseBody::ThreadMessageWithdrawn {
        outcome: WithdrawalOutcome::Withdrawn,
    };
    let answer = outcome(&thread.client, request);
    assert_eq!(answer, Outcome::Result(withdrawn));
    let items = thread.wait_for_turns(1);
    assert_eq!(item(&items, &steer).turn_id, None);
    let sent = fs::read_to_string(&stdin).unwrap();
    assert_eq!(sent.matches("Take this back").count(), 1);
    assert_eq!(sent.matches("cancel_async_message").count(), 1);
}

#[test]
fn a_harness_that_cannot_start_does_not_use_up_the_queue() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(TurnSpec::new().with_action(Action::wait_for_interrupt()))
        .with_turn(says("Never said"));
    let claude = FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Start");
    wait_for("the prompt", || claude.was_sent("Start").then_some(()));
    // The change has the next message launch another process, which there is no program for.
    let options = ThreadOptions {
        model: Some("opus".to_owned()),
        ..ThreadOptions::default()
    };
    enqueue(&thread, "First");
    enqueue(&thread, "Second");
    enqueue(&thread, "Third");
    thread.set(options);
    fs::remove_file(home.claude()).unwrap();
    end_holders(&home);

    // The first message meets the missing program, and the others wait for the user.
    let items = thread.wait_for_turns(2);
    let failed = TurnOutcome::Failed;
    assert_eq!(outcomes(&items)[1], failed);
    assert_eq!(messages(&items), ["Start", "First"]);
    let held = queue(&home, &thread.thread_id).unwrap();
    assert!(held.held);
    assert_eq!(queued_texts(&home, &thread.thread_id), ["Second", "Third"]);

    FakeClaude::install(
        &home,
        &Scenario::claude()
            .with_turn(says("One"))
            .with_turn(says("Two"))
            .with_turn(says("Three")),
    );
    thread.send("Try again");
    let items = thread.wait_for_turns(5);
    let sent = ["Start", "First", "Try again", "Second", "Third"];
    assert_eq!(messages(&items), sent);
}

/// Kills every Harness, and returns once each has exited.
fn end_holders(home: &Home) {
    for socket in home.holder_sockets() {
        wait_for("the Harness's exit", || kill_harness(&socket));
    }
}

/// Kills a holder's Harness, and leaves its exit for Steady to take in. `None` asks to try again: a
/// holder serves one connection at a time, so Steady's next one can replace this one before the
/// holder has read the signal, which is then lost.
fn kill_harness(socket: &Path) -> Option<()> {
    let Ok(mut holder) = HolderClient::connect(socket) else {
        // A holder that Steady has taken the exit from has removed its socket.
        return (!socket.exists()).then_some(());
    };
    holder.signal(Signal::Kill).ok()?;
    holder.read_from(0).ok()?;
    loop {
        match holder.next_message_timeout(PATIENCE).ok()?? {
            HolderMessage::Record(record) if matches!(record.record, Record::Exit { .. }) => {
                return Some(());
            }
            HolderMessage::CursorOutOfRange { acknowledged, .. } => {
                holder.read_from(acknowledged).ok()?;
            }
            _ => {}
        }
    }
}

/// An ACP v1 agent, which can't be steered, and the options that a Thread on it has.
fn install_acp(home: &Home, scenario: &Scenario) -> (FakeClaude, ThreadOptions) {
    let program = home.claude().with_file_name("gemini");
    let agent = FakeClaude::install_at(&program, scenario);
    // The fake doesn't know the arguments that turn Gemini CLI into an ACP agent.
    let script = fs::read_to_string(&program).unwrap();
    fs::write(&program, script.replace(r#" "$@""#, "")).unwrap();
    let options = ThreadOptions {
        profile: Some("gemini".to_owned()),
        ..ThreadOptions::default()
    };
    (agent, options)
}

fn follower_on_acp(home: &Home, scenario: &Scenario) -> (FakeClaude, Follower) {
    let (agent, options) = install_acp(home, scenario);
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(options));
    (agent, thread)
}

#[test]
fn a_harness_that_cannot_be_steered_queues_and_is_interrupted_to_send_now() {
    let home = Home::new();
    let scenario = Scenario::acp_v1()
        .with_turn(TurnSpec::new().with_action(Action::wait_for_interrupt()))
        .with_turn(says("Now this"))
        .with_turn(says("Then that"));
    let _steady = home.start(options(&home));
    let (agent, thread) = follower_on_acp(&home, &scenario);
    thread.send("Start");
    wait_for("the prompt", || agent.was_sent("Start").then_some(()));

    let (first, queued) = send(&thread, "First", Some(FollowUp::Steer));
    assert!(queued);
    let second = enqueue(&thread, "Second");
    let send_now = RequestBody::ThreadQueueSendNow {
        thread_id: thread.thread_id.clone(),
        item_id: second.clone(),
    };
    assert!(ask(&thread, send_now).is_ok());

    let items = thread.wait_for_turns(3);
    assert_eq!(outcomes(&items), [INTERRUPTED, COMPLETED, COMPLETED]);
    assert_eq!(messages(&items), ["Start", "Second", "First"]);
    let turns = turns(&items);
    assert_eq!(item(&items, &second).turn_id.as_ref(), Some(&turns[1]));
    assert_eq!(item(&items, &first).turn_id.as_ref(), Some(&turns[2]));
}

/// Makes the lines of the fake agent `program` that contain `marker`, and all that follow them,
/// wait until the returned file is there.
fn hold_back(program: &Path, marker: &str) -> PathBuf {
    let release = program.with_file_name("release");
    let script = fs::read_to_string(program).unwrap();
    let script = script.replace("\nexec ", "\n");
    let dir = program.parent().unwrap();
    fs::write(
        program,
        format!(
            r#"{script} | while IFS= read -r line; do
    case "$line" in *'{marker}'*)
        while [ -d '{dir}' ] && [ ! -e '{release}' ]; do sleep 0.02; done;;
    esac
    printf '%s\n' "$line"
done
"#,
            script = script.trim_end(),
            dir = dir.display(),
            release = release.display(),
        ),
    )
    .unwrap();
    release
}

/// An ACP v1 agent that works on "Start" until it is interrupted, and doesn't answer for that
/// before the returned file is there. Another message during the next Turn would cancel that.
fn slow_to_cancel(home: &Home) -> (Follower, PathBuf, PathBuf) {
    let scenario = Scenario::acp_v1()
        .with_turn(TurnSpec::new().with_action(Action::wait_for_interrupt()))
        .with_turn(
            TurnSpec::new()
                .with_action(Action::WaitForInterrupt {
                    timeout_ms: Some(300),
                })
                .with_action(Action::text(["One"])),
        )
        .with_turn(says("Two"))
        .with_turn(says("Three"));
    let (agent, thread) = follower_on_acp(home, &scenario);
    let program = home.claude().with_file_name("gemini");
    let release = hold_back(&program, "cancelled");
    thread.send("Start");
    wait_for("the prompt", || agent.was_sent("Start").then_some(()));
    let stdin = program.with_file_name("fake").join("stdin.jsonl");
    (thread, release, stdin)
}

/// Waits until the agent has been sent `count` cancels.
fn wait_for_cancels(stdin: &Path, count: usize) {
    wait_for("the cancel", || {
        let sent = fs::read_to_string(stdin).unwrap_or_default();
        (sent.matches("session/cancel").count() >= count).then_some(())
    });
}

fn send_now(thread: &Follower, item_id: &ItemId) {
    let body = RequestBody::ThreadQueueSendNow {
        thread_id: thread.thread_id.clone(),
        item_id: item_id.clone(),
    };
    assert!(ask(thread, body).is_ok());
}

/// agy, which wakes by itself after the first prompt and runs a tool until it is interrupted. As
/// agy 1.6.4 does, it then only says that the tool failed.
const WAKING_AGY: &str = r#"
update() {
    printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":%s}}\n' "$1"
}
answer() {
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$1"
}
prompts=0
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
    *'"initialize"'*)
        answer '{"protocolVersion":1,"agentCapabilities":{"loadSession":true},"agentInfo":{"name":"Antigravity ACP Server","version":"1.6.4"},"authMethods":[]}';;
    *'"session/new"'*)
        answer '{"sessionId":"s1"}';;
    *'"session/prompt"'*)
        prompts=$((prompts + 1))
        update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Done"},"messageId":"step-'$prompts'"}'
        answer '{"stopReason":"end_turn"}'
        if [ $prompts = 1 ]; then
            update '{"sessionUpdate":"tool_call","toolCallId":"call-1","status":"in_progress","kind":"execute","title":"sleep 30"}'
        fi;;
    *'"session/cancel"'*)
        update '{"sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"failed"}'
        update '{"sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"failed","rawOutput":{"output":"canceled"}}';;
    *'"id":'*)
        answer '{}';;
    esac
done"#;

#[test]
fn a_message_queued_while_agy_woke_by_itself_goes_out_after_an_interrupt() {
    let home = Home::new();
    write_script(&home.claude().with_file_name("agy"), WAKING_AGY);
    let _steady = home.start(options(&home));
    let on_agy = ThreadOptions {
        profile: Some("agy".to_owned()),
        ..ThreadOptions::default()
    };
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_agy));
    thread.send("Start");
    thread.wait_until("the wake", |items| turns(items).len() == 2);
    let queued = enqueue(&thread, "Queued");

    thread.interrupt();
    let items = thread.wait_for_turns(3);
    assert_eq!(outcomes(&items), [COMPLETED, INTERRUPTED, COMPLETED]);
    assert_eq!(messages(&items), ["Start", "Queued"]);
    let turns = turns(&items);
    assert_eq!(turns.len(), 3);
    assert_eq!(item(&items, &queued).turn_id.as_ref(), Some(&turns[2]));
    assert_eq!(thread.state(), ThreadState::Idle);
}

#[test]
fn a_second_message_sent_now_does_not_drop_the_first() {
    let home = Home::new();
    let _steady = home.start(options(&home));
    let (thread, release, stdin) = slow_to_cancel(&home);
    let first = enqueue(&thread, "First");
    let second = enqueue(&thread, "Second");
    send_now(&thread, &first);
    send_now(&thread, &second);
    // Both have reached the adapter, which still waits for the agent.
    wait_for_cancels(&stdin, 2);
    fs::write(release, "").unwrap();

    let items = thread.wait_for_turns(3);
    assert_eq!(outcomes(&items), [INTERRUPTED, COMPLETED, COMPLETED]);
    assert_eq!(messages(&items), ["Start", "First", "Second"]);
    let turns = turns(&items);
    assert_eq!(item(&items, &first).turn_id.as_ref(), Some(&turns[1]));
    assert_eq!(item(&items, &second).turn_id.as_ref(), Some(&turns[2]));
}

#[test]
fn a_message_that_the_adapter_still_holds_can_be_withdrawn() {
    let home = Home::new();
    let _steady = home.start(options(&home));
    let (thread, release, stdin) = slow_to_cancel(&home);
    let held = enqueue(&thread, "Held");
    send_now(&thread, &held);
    wait_for_cancels(&stdin, 1);

    // ACP can't take a message back, but the agent was never given this one.
    assert_eq!(withdraw(&thread, &held), Ok(WithdrawalOutcome::Withdrawn));
    fs::write(release, "").unwrap();
    let items = thread.wait_for_turns(1);
    assert_eq!(outcomes(&items), [INTERRUPTED]);
    assert_eq!(item(&items, &held).turn_id, None);
    assert!(!fs::read_to_string(&stdin).unwrap().contains("Held"));
}

#[test]
fn a_stop_takes_back_the_message_that_the_adapter_still_holds() {
    let home = Home::new();
    let _steady = home.start(options(&home));
    let (thread, release, stdin) = slow_to_cancel(&home);
    let first = enqueue(&thread, "First");
    enqueue(&thread, "Second");
    send_now(&thread, &first);
    wait_for_cancels(&stdin, 1);

    stop(&thread);
    wait_for("the message in the queue", || {
        (queued_texts(&home, &thread.thread_id) == ["First", "Second"]).then_some(())
    });
    assert!(queue(&home, &thread.thread_id).unwrap().held);
    fs::write(release, "").unwrap();
    let items = thread.wait_for_turns(1);
    assert_eq!(outcomes(&items), [INTERRUPTED]);
    assert_eq!(item(&items, &first).turn_id, None);
    assert!(!fs::read_to_string(&stdin).unwrap().contains("First"));

    thread.send("Go on");
    let items = thread.wait_for_turns(4);
    let sent = ["Start", "First", "Go on", "First", "Second"];
    assert_eq!(messages(&items), sent);
}

#[test]
fn a_stop_from_above_does_not_record_an_unsent_message_as_read() {
    let home = Home::new();
    let _steady = home.start(Options {
        requests: Arc::new(Delegates),
        ..options(&home)
    });
    let scenario =
        Scenario::acp_v1().with_turn(TurnSpec::new().with_action(Action::wait_for_interrupt()));
    let (agent, acp) = install_acp(&home, &scenario);
    let program = home.claude().with_file_name("gemini");
    let release = hold_back(&program, "cancelled");
    let parent = Follower::of_a_new_thread(&home);
    let child = delegated_with(&home, &parent, Some(acp));
    child.send("Start");
    wait_for("the prompt", || agent.was_sent("Start").then_some(()));
    let held = enqueue(&child, "Held");
    send_now(&child, &held);
    wait_for_cancels(&program.with_file_name("fake").join("stdin.jsonl"), 1);

    stop(&parent);
    fs::write(release, "").unwrap();
    let items = child.wait_for_turns(1);
    assert_eq!(outcomes(&items), [INTERRUPTED]);
    assert_eq!(item(&items, &held).turn_id, None);
    let ItemKind::UserMessage { withdrawn, .. } = item(&items, &held).kind else {
        panic!("not a message");
    };
    assert!(withdrawn);
}

/// Claude with an unread steer and a Stop that asks for it back, which Claude doesn't answer
/// before the returned file is there.
fn stopping_with_a_steer(home: &Home) -> (Follower, ItemId, PathBuf) {
    let scenario = Scenario::claude()
        .with_turn(held_turn("Never said"))
        .with_turn(says("One"))
        .with_turn(says("Two"));
    let claude = FakeClaude::install(home, &scenario);
    let release = hold_back(&home.claude(), "cancelled");
    let thread = Follower::of_a_new_thread(home);
    start_held(&thread);
    let (steer, _) = send(&thread, "Steer", None);
    wait_for("the steer", || claude.was_sent("Steer").then_some(()));
    stop(&thread);
    (thread, steer, release)
}

#[test]
fn a_steer_withdrawn_while_a_stop_asks_for_it_is_not_queued() {
    let home = Home::new();
    let _steady = home.start(options(&home));
    let (thread, steer, release) = stopping_with_a_steer(&home);
    let request = thread.client.request(RequestBody::ThreadMessageWithdraw {
        thread_id: thread.thread_id.clone(),
        item_id: steer.clone(),
    });
    // Nothing that clients see says that Steady has the request, so look at what it keeps.
    let database = Connection::open(home.paths().database()).unwrap();
    wait_for("the withdrawal", || {
        let asked: bool = database
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM harness_sessions
                 WHERE instr(mapping_state, '\"asked\"') > 0)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        asked.then_some(())
    });
    fs::write(release, "").unwrap();

    let withdrawn = ResponseBody::ThreadMessageWithdrawn {
        outcome: WithdrawalOutcome::Withdrawn,
    };
    let answer = outcome(&thread.client, request);
    assert_eq!(answer, Outcome::Result(withdrawn));
    thread.wait_for_turns(1);
    assert_eq!(queue(&home, &thread.thread_id), None);
    thread.send("Go on");
    let items = thread.wait_for_turns(2);
    assert_eq!(messages(&items), ["Start", "Steer", "Go on"]);
}

#[test]
fn a_steer_that_comes_back_late_does_not_hold_what_was_sent_since() {
    let home = Home::new();
    let _steady = home.start(options(&home));
    let (thread, _, release) = stopping_with_a_steer(&home);
    enqueue(&thread, "Since the Stop");
    fs::write(release, "").unwrap();

    let items = thread.wait_for_turns(3);
    assert_eq!(outcomes(&items), [INTERRUPTED, COMPLETED, COMPLETED]);
    let sent = ["Start", "Steer", "Steer", "Since the Stop"];
    assert_eq!(messages(&items), sent);
}

#[test]
fn an_interrupt_ends_only_the_turn_and_a_stop_holds_the_queue_too() {
    let home = Home::new();
    let waits = || TurnSpec::new().with_action(Action::wait_for_interrupt());
    let scenario = Scenario::claude()
        .with_turn(waits())
        .with_turn(waits())
        .with_turn(says("Hello again"))
        .with_turn(says("At last"));
    let claude = FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Start");
    wait_for("the prompt", || claude.was_sent("Start").then_some(()));
    enqueue(&thread, "First");
    enqueue(&thread, "Second");

    thread.interrupt();
    let items = thread.wait_until("the queued message", |items| turns(items).len() == 2);
    assert_eq!(messages(&items), ["Start", "First"]);

    let stop = RequestBody::ThreadStop {
        thread_id: thread.thread_id.clone(),
    };
    assert_eq!(
        ask(&thread, stop.clone()),
        Ok(ResponseBody::ThreadStopRequested)
    );
    let items = thread.wait_for_turns(2);
    assert_eq!(outcomes(&items), [INTERRUPTED; 2]);
    assert_eq!(thread.state(), ThreadState::Interrupted);
    let held = queue(&home, &thread.thread_id).unwrap();
    assert!(held.held);
    assert_eq!(held.messages[0].text, "Second");
    // Nothing runs, so there is nothing more to stop.
    let refused = ask(&thread, stop).unwrap_err();
    assert_eq!(refused.code, ErrorCode::ThreadNotWorking);

    // The next message sets the queue going again.
    thread.send("Hello");
    let items = thread.wait_for_turns(4);
    assert_eq!(messages(&items), ["Start", "First", "Hello", "Second"]);
}

#[test]
fn a_stop_puts_the_steers_that_the_agent_has_not_read_back_into_the_queue() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(held_turn("Never said"))
        .with_turn(says("One"))
        .with_turn(says("Two"))
        .with_turn(says("Three"))
        .with_turn(says("Four"));
    let claude = FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    start_held(&thread);
    enqueue(&thread, "Queued");
    let (first, _) = send(&thread, "First steer", None);
    send(&thread, "Second steer", None);
    wait_for("the steers", || {
        claude.was_sent("Second steer").then_some(())
    });

    stop(&thread);
    let items = thread.wait_for_turns(1);
    assert_eq!(outcomes(&items), [INTERRUPTED]);
    wait_for("the steers in the queue", || {
        let queued = queued_texts(&home, &thread.thread_id);
        (queued == ["First steer", "Second steer", "Queued"]).then_some(())
    });
    assert!(queue(&home, &thread.thread_id).unwrap().held);
    assert_eq!(item(&thread.items(), &first).turn_id, None);
    assert_eq!(thread.state(), ThreadState::Interrupted);

    // Nothing ran meanwhile, and all of it goes out after the next message.
    thread.send("Go on");
    let items = thread.wait_for_turns(5);
    let sent = messages(&items);
    assert_eq!(
        sent[3..],
        ["Go on", "First steer", "Second steer", "Queued"]
    );
}

/// A Claude with Background work of its own, which `stead-fake-harness` doesn't have: a command and
/// a Subagent run after every Turn. A message with "hold" in it starts a Turn that goes on until it
/// is interrupted. As the real one does, it starts a Turn when that Subagent is stopped by itself.
struct Busy {
    stdin: PathBuf,
    alive: PathBuf,
}

impl Busy {
    fn install(home: &Home) -> Self {
        let stdin = home.paths().state.join("busy-stdin");
        let alive = home.paths().state.join("busy-alive");
        fs::create_dir_all(&home.paths().state).unwrap();
        let script = format!(
            r#"
echo $$ >> "{alive}"
trap 'exit 143' TERM
field() {{ printf '%s' "$line" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }}
answer() {{ printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":%s}}}}\n' "$(field request_id)" "$1"; }}
turn_of() {{
    printf '{{"type":"system","subtype":"init","session_id":"s","claude_code_version":"2.1.348","user_message_uuids":["%s"]}}\n' "$1"
    printf '{{"type":"user","uuid":"%s","isReplay":true,"session_id":"s","message":{{"role":"user","content":[]}}}}\n' "$1"
    printf '{{"type":"system","subtype":"background_tasks_changed","tasks":[{{"task_id":"c","task_type":"local_bash","description":"tests"}},{{"task_id":"a","task_type":"local_agent","description":"review"}}]}}\n'
}}
while IFS= read -r line; do
    printf '%s\n' "$line" >> "{stdin}"
    case "$line" in
        *'"subtype":"initialize"'*) answer '{{"claude_code_version":"2.1.348","current_permission_mode":"bypassPermissions","commands":[],"models":[]}}';;
        *'"subtype":"interrupt"'*)
            answer '{{"still_queued":[]}}'
            printf '{{"type":"result","subtype":"error_during_execution","is_error":true,"terminal_reason":"aborted_streaming","num_turns":1,"session_id":"s","errors":[]}}\n';;
        *'"subtype":"stop_task"'*)
            answer '{{}}'
            printf '{{"type":"system","subtype":"task_notification","task_id":"a","status":"stopped","summary":"review","run_id":"r"}}\n'
            printf '{{"type":"system","subtype":"init","session_id":"s","claude_code_version":"2.1.348"}}\n'
            printf '{{"type":"assistant","uuid":"w","session_id":"s","message":{{"id":"w","role":"assistant","content":[{{"type":"text","text":"It was stopped"}}]}}}}\n';;
        *'"type":"control_request"'*) answer '{{}}';;
        *hold*) turn_of "$(field uuid)";;
        *'"type":"user"'*)
            turn_of "$(field uuid)"
            printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"s","result":"ok"}}\n';;
    esac
done
"#,
            alive = alive.display(),
            stdin = stdin.display(),
        );
        home.install(&script);
        Self { stdin, alive }
    }

    fn was_sent(&self, text: &str) -> bool {
        fs::read_to_string(&self.stdin).is_ok_and(|sent| sent.contains(text))
    }

    /// How many processes have been started, and how many of them still run.
    fn processes(&self) -> (usize, usize) {
        let pids = fs::read_to_string(&self.alive).unwrap_or_default();
        let runs = |pid: &&str| {
            let kill = std::process::Command::new("kill")
                .args(["-0", pid])
                .output();
            kill.is_ok_and(|kill| kill.status.success())
        };
        (pids.lines().count(), pids.lines().filter(runs).count())
    }
}

/// The names of the Background work in a Thread's record.
fn background_work(home: &Home, thread_id: &ThreadId) -> Vec<String> {
    let record = index_record(home, THREAD_RECORD_KIND, thread_id).unwrap();
    let entries = record["background_work"]["entries"].as_array().cloned();
    let entries = entries.unwrap_or_default().into_iter();
    entries
        .map(|entry| entry["description"].as_str().unwrap().to_owned())
        .collect()
}

fn stop(thread: &Follower) {
    let body = RequestBody::ThreadStop {
        thread_id: thread.thread_id.clone(),
    };
    assert_eq!(ask(thread, body), Ok(ResponseBody::ThreadStopRequested));
}

#[test]
fn a_stop_during_a_turn_leaves_background_work_and_one_between_turns_ends_it() {
    let home = Home::new();
    let claude = Busy::install(&home);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("hold on");
    thread.wait_until("the Turn", |items| turns(items).len() == 1);
    wait_for("the Background work", || {
        (background_work(&home, &thread.thread_id).len() == 2).then_some(())
    });
    // Claude would end the Subagent with the Turn if it weren't told not to.
    assert!(claude.was_sent(r#""perTaskStopAffordance":true"#));

    stop(&thread);
    let items = thread.wait_for_turns(1);
    assert_eq!(outcomes(&items), [INTERRUPTED]);
    let left = background_work(&home, &thread.thread_id);
    assert_eq!(left, ["tests", "review"]);
    assert_eq!(claude.processes(), (1, 1));

    stop(&thread);
    wait_for("the end of the Background work", || {
        background_work(&home, &thread.thread_id)
            .is_empty()
            .then_some(())
    });
    wait_for("the end of the process", || {
        (claude.processes() == (1, 0)).then_some(())
    });
    // No Turn came of it, and the next message goes on in the same session.
    assert_eq!(turns(&thread.items()).len(), 1);
    thread.send("Hello");
    let items = thread.wait_for_turns(2);
    assert_eq!(outcomes(&items), [INTERRUPTED, COMPLETED]);
    assert_eq!(claude.processes(), (2, 1));
}

/// Steady's requests, where a Thread whose title is another's id is Delegated by that one. No
/// request delegates yet.
struct Delegates;

impl Requests for Delegates {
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
        let outcome = SteadyRequests.apply(tx, principal, body, profiles, repo, now)?;
        if let Outcome::Result(ResponseBody::ThreadCreated { thread }) = &outcome
            && let Some(parent) = &thread.title
        {
            let parent = json!({ "type": "delegated", "thread_id": parent }).to_string();
            tx.execute(
                "UPDATE threads SET parent = ?2 WHERE id = ?1",
                [thread.id.as_str(), &parent],
            )?;
        }
        Ok(outcome)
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

fn delegated_by(home: &Home, parent: &Follower) -> Follower {
    delegated_with(home, parent, None)
}

fn delegated_with(home: &Home, parent: &Follower, options: Option<ThreadOptions>) -> Follower {
    let (client, _) = home.connect();
    let request = client.request(RequestBody::ThreadCreate {
        cwd: "/".to_owned(),
        title: Some(parent.thread_id.to_string()),
        options: options.map(Box::new),
        workspace: None,
    });
    match outcome(&client, request) {
        Outcome::Result(ResponseBody::ThreadCreated { thread }) => {
            Follower::follow(client, thread.id)
        }
        other => panic!("not a new Thread: {other:?}"),
    }
}

#[test]
fn a_stop_ends_every_turn_and_all_background_work_below() {
    let home = Home::new();
    let claude = Busy::install(&home);
    let _steady = home.start(Options {
        requests: Arc::new(Delegates),
        ..options(&home)
    });
    // The parent does nothing itself, its child is between Turns, and its grandchild in one.
    let parent = Follower::of_a_new_thread(&home);
    let child = delegated_by(&home, &parent);
    let grandchild = delegated_by(&home, &child);
    let bystander = Follower::of_a_new_thread(&home);
    child.send("Hello");
    child.wait_for_turns(1);
    grandchild.send("hold on");
    bystander.send("hold on too");
    grandchild.wait_until("its Turn", |items| turns(items).len() == 1);
    bystander.wait_until("its Turn", |items| turns(items).len() == 1);
    enqueue(&grandchild, "And then");

    stop(&parent);
    let items = grandchild.wait_for_turns(1);
    assert_eq!(outcomes(&items), [INTERRUPTED]);
    wait_for("the end of both processes", || {
        (claude.processes() == (3, 1)).then_some(())
    });
    for thread in [&child, &grandchild] {
        wait_for("the end of the Background work", || {
            background_work(&home, &thread.thread_id)
                .is_empty()
                .then_some(())
        });
        assert_eq!(outcomes(&thread.items()).len(), 1);
    }
    assert_eq!(child.state(), ThreadState::Idle);
    assert_eq!(grandchild.state(), ThreadState::Interrupted);
    assert!(queue(&home, &grandchild.thread_id).unwrap().held);
    assert_eq!(bystander.state(), ThreadState::Working);

    // A message sent after the stop is new work.
    child.send("Hello again");
    assert_eq!(outcomes(&child.wait_for_turns(2)), [COMPLETED; 2]);
}
