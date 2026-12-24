//! Public-seam tests for messages sent to Claude while it works: when they count as read, and how
//! one that wasn't is withdrawn.
//!
//! The wire lines follow what `claude -p` 2.1.348 writes. `claude_replay.rs` replays recorded ones.

#[path = "common/claude.rs"]
mod common;

use serde_json::{Value, json};
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream};
use stead_harness::capabilities::Capability;
use stead_harness::claude::ClaudeAdapter;
use stead_harness::command::{Attachment, Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{Event, EventKind, NoticeLevel, TurnOutcome, WithdrawalOutcome};

use common::{events, feed, ready, replay, restart, success, unrecognized, written};

fn steer(id: &str, text: &str) -> Command {
    let content = vec![ContentBlock::text(text)];
    Command::new(CommandId::new(id), CommandBody::Steer { content })
}

fn withdraw(id: &str, steer: &str) -> Command {
    let steer = CommandId::new(steer);
    Command::new(CommandId::new(id), CommandBody::WithdrawSteer { steer })
}

/// Sends a message and returns the uuid Claude knows it by.
fn sent(adapter: &mut ClaudeAdapter, command: Command) -> String {
    adapter.handle_command(command);
    let (_, message) = written(adapter);
    message["uuid"].as_str().unwrap().to_owned()
}

fn lifecycle(uuid: &str, state: &str) -> Value {
    json!({"type": "command_lifecycle", "command_uuid": uuid, "state": state})
}

/// Claude's answer to the request that `written` returned.
fn answer(request: &Value, response: Value) -> Value {
    json!({"type": "control_response", "response": {
        "subtype": "success", "request_id": request["request_id"], "response": response}})
}

fn finished(steer: &str, outcome: WithdrawalOutcome) -> Event {
    Event::new(EventKind::SteerWithdrawalFinished {
        steer: CommandId::new(steer),
        outcome,
    })
}

/// The command and content of each user message among the events.
fn messages(events: &[Event]) -> Vec<(Option<&str>, &[ContentBlock])> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::UserMessage {
                command_id,
                content,
            } => Some((command_id.as_ref().map(CommandId::as_str), &content[..])),
            _ => None,
        })
        .collect()
}

#[test]
fn claude_withdraws_steers_and_says_when_it_read_one() {
    let capabilities = ready().static_capabilities();
    assert!(capabilities.supports(Capability::WithdrawSteer));
    assert!(capabilities.supports(Capability::ReportsSteerRead));
}

#[test]
fn an_unread_steer_is_withdrawn_once_claude_has_dropped_it() {
    let mut adapter = ready();
    let uuid = sent(&mut adapter, steer("cmd-1", "Also check the docs"));
    feed(&mut adapter, &[lifecycle(&uuid, "queued")]);
    adapter.handle_command(withdraw("cmd-2", "cmd-1"));
    let (command_id, request) = written(&mut adapter);
    assert_eq!(command_id, Some(CommandId::new("cmd-2")));
    assert_eq!(
        request["request"],
        json!({"subtype": "cancel_async_message", "message_uuid": uuid})
    );

    // Claude says so twice, and it is reported once.
    let mut adapter = restart(&adapter);
    feed(&mut adapter, &[lifecycle(&uuid, "cancelled")]);
    let mut adapter = restart(&adapter);
    let cancelled = json!({"cancelled": true, "message_uuid": uuid});
    feed(&mut adapter, &[answer(&request, cancelled)]);
    assert_eq!(
        events(&mut adapter),
        [finished("cmd-1", WithdrawalOutcome::Withdrawn)]
    );
}

/// Claude answers `cancelled: false` for a message it has just taken, and also for one that it
/// was still taking in, which it then drops after all.
#[test]
fn a_message_claude_did_not_cancel_at_once_is_settled_by_what_becomes_of_it() {
    for (state, outcome) in [
        ("started", WithdrawalOutcome::AlreadyRead),
        ("cancelled", WithdrawalOutcome::Withdrawn),
    ] {
        let mut adapter = ready();
        let uuid = sent(&mut adapter, steer("cmd-1", "heron"));
        adapter.handle_command(withdraw("cmd-2", "cmd-1"));
        let (_, request) = written(&mut adapter);
        feed(
            &mut adapter,
            &[answer(&request, json!({"cancelled": false}))],
        );
        assert_eq!(events(&mut adapter), []);

        let mut adapter = restart(&adapter);
        feed(&mut adapter, &[lifecycle(&uuid, state)]);
        assert_eq!(events(&mut adapter), [finished("cmd-1", outcome)]);
    }
}

#[test]
fn a_steer_read_before_claude_got_the_withdrawal_is_reported_as_both() {
    let mut adapter = ready();
    let uuid = sent(&mut adapter, steer("cmd-1", "heron"));
    adapter.handle_command(withdraw("cmd-2", "cmd-1"));
    let (_, request) = written(&mut adapter);
    // In the middle of a Turn the echo comes first.
    let lines = [
        replay(&uuid, json!("heron")),
        lifecycle(&uuid, "started"),
        answer(&request, json!({"cancelled": false})),
        lifecycle(&uuid, "completed"),
    ];
    feed(&mut adapter, &lines);
    let events = events(&mut adapter);
    let heron = [ContentBlock::text("heron")];
    assert_eq!(messages(&events), [(Some("cmd-1"), &heron[..])]);
    assert_eq!(
        events.last(),
        Some(&finished("cmd-1", WithdrawalOutcome::AlreadyRead))
    );
    assert_eq!(events.len(), 3, "{events:?}");
}

#[test]
fn a_steer_known_to_be_read_is_not_withdrawn() {
    let mut adapter = ready();
    let uuid = sent(&mut adapter, steer("cmd-1", "heron"));
    // At the start of a Turn, Claude takes the message before it echoes it.
    feed(&mut adapter, &[lifecycle(&uuid, "started")]);
    let mut adapter = restart(&adapter);
    let too_late = || finished("cmd-1", WithdrawalOutcome::AlreadyRead);
    adapter.handle_command(withdraw("cmd-2", "cmd-1"));
    assert_eq!(events(&mut adapter), [too_late()]);

    feed(&mut adapter, &[replay(&uuid, json!("heron"))]);
    assert_eq!(messages(&events(&mut adapter)).len(), 1);
    adapter.handle_command(withdraw("cmd-3", "cmd-1"));
    assert_eq!(events(&mut adapter), [too_late()]);
}

/// The Turn it started was interrupted before Claude echoed it.
#[test]
fn a_message_claude_has_taken_is_never_withdrawn() {
    let mut adapter = ready();
    let uuid = sent(&mut adapter, steer("cmd-1", "/compact"));
    feed(&mut adapter, &[lifecycle(&uuid, "started")]);
    adapter.handle_command(withdraw("cmd-2", "cmd-1"));
    feed(&mut adapter, &[lifecycle(&uuid, "cancelled")]);
    assert_eq!(
        events(&mut adapter),
        [finished("cmd-1", WithdrawalOutcome::AlreadyRead)]
    );
    feed(&mut adapter, &[replay(&uuid, json!("/compact"))]);
    let compact = [ContentBlock::text("/compact")];
    assert_eq!(
        messages(&events(&mut adapter)),
        [(Some("cmd-1"), &compact[..])]
    );
}

#[test]
fn messages_claude_joined_keep_their_own_text_and_command() {
    let mut adapter = ready();
    let first = sent(&mut adapter, steer("cmd-1", "Word: heron"));
    let notes = Attachment::path("/work/notes.txt");
    let content = vec![
        ContentBlock::text("Word: maple"),
        ContentBlock::attachment(notes),
    ];
    let second = Command::new(
        CommandId::new("cmd-2"),
        CommandBody::Steer {
            content: content.clone(),
        },
    );
    let second = sent(&mut adapter, second);
    let mut adapter = restart(&adapter);
    let joined = json!([
        {"type": "text", "text": "Word: heron\n"},
        {"type": "text", "text": "Word: maple"},
        {"type": "text", "text": "@\"/work/notes.txt\""},
    ]);
    let lines = [
        replay(&first, json!([{"type": "text", "text": "Word: heron"}])),
        lifecycle(&first, "started"),
        lifecycle(&second, "started"),
        replay(&second, joined),
    ];
    feed(&mut adapter, &lines);
    let events = events(&mut adapter);
    let heron = [ContentBlock::text("Word: heron")];
    assert_eq!(
        messages(&events),
        [(Some("cmd-1"), &heron[..]), (Some("cmd-2"), &content[..])]
    );
}

#[test]
fn the_end_of_an_interrupted_turn_withdraws_nothing() {
    let mut adapter = ready();
    let uuid = sent(&mut adapter, steer("cmd-1", "heron"));
    let mut aborted = success();
    aborted["terminal_reason"] = json!("aborted_tools");
    let lines = [
        lifecycle(&uuid, "started"),
        replay(&uuid, json!("heron")),
        aborted,
        lifecycle(&uuid, "cancelled"),
    ];
    feed(&mut adapter, &lines);
    assert_eq!(
        events(&mut adapter).last(),
        Some(&Event::new(EventKind::TurnFinished {
            outcome: TurnOutcome::Interrupted
        }))
    );
}

#[test]
fn a_message_claude_drops_by_itself_counts_as_withdrawn() {
    for state in ["cancelled", "discarded", "refused"] {
        let mut adapter = ready();
        let uuid = sent(&mut adapter, steer("cmd-1", "heron"));
        feed(
            &mut adapter,
            &[lifecycle(&uuid, "queued"), lifecycle(&uuid, state)],
        );
        assert_eq!(
            events(&mut adapter),
            [finished("cmd-1", WithdrawalOutcome::Withdrawn)]
        );
    }
}

#[test]
fn a_withdrawal_claude_refuses_is_reported_and_the_message_can_still_be_read() {
    let mut adapter = ready();
    let uuid = sent(&mut adapter, steer("cmd-1", "heron"));
    adapter.handle_command(withdraw("cmd-2", "cmd-1"));
    let (_, request) = written(&mut adapter);
    let refusal = json!({"type": "control_response", "response": {
        "subtype": "error", "request_id": request["request_id"], "error": "unknown subtype"}});
    feed(&mut adapter, &[refusal, lifecycle(&uuid, "started")]);
    let refused = EventKind::Notice {
        level: NoticeLevel::Error,
        text: "Claude refused: unknown subtype".to_owned(),
    };
    assert_eq!(
        events(&mut adapter),
        [
            Event::new(refused),
            finished("cmd-1", WithdrawalOutcome::AlreadyRead)
        ]
    );
}

#[test]
fn a_withdrawal_still_open_when_the_output_ends_succeeded() {
    let mut adapter = ready();
    sent(&mut adapter, steer("cmd-1", "heron"));
    sent(&mut adapter, steer("cmd-2", "maple"));
    adapter.handle_command(withdraw("cmd-3", "cmd-2"));
    written(&mut adapter);
    adapter.finish_output(OutputStream::Stdout);
    // The other message is Steady's to send again.
    assert_eq!(
        events(&mut adapter),
        [finished("cmd-2", WithdrawalOutcome::Withdrawn)]
    );
}

#[test]
fn a_changed_lifecycle_or_answer_is_reported() {
    let mut adapter = ready();
    sent(&mut adapter, steer("cmd-1", "heron"));
    let changed = json!({"type": "command_lifecycle", "state": "started"});
    feed(&mut adapter, std::slice::from_ref(&changed));
    adapter.handle_command(withdraw("cmd-2", "cmd-1"));
    let outputs = adapter.drain_outputs();
    let [
        AdapterOutput::Event { event },
        AdapterOutput::WriteBytes(write),
    ] = &outputs[..]
    else {
        panic!("unexpected {outputs:?}");
    };
    assert_eq!(*event, unrecognized("command_lifecycle", changed));
    let request: Value = serde_json::from_slice(&write.bytes).unwrap();
    let changed = answer(&request, json!({"dropped": true}));
    feed(&mut adapter, std::slice::from_ref(&changed));
    assert_eq!(
        events(&mut adapter),
        [unrecognized("control_response", changed)]
    );
}

/// The state of a Steady from before withdrawals has the commands of the messages, but not what
/// they say.
#[test]
fn a_state_saved_before_withdrawals_existed_still_loads() {
    let mut adapter = ready();
    let first = sent(&mut adapter, steer("cmd-1", "heron"));
    sent(&mut adapter, steer("cmd-2", "maple"));
    let mut blob = adapter.save_state().unwrap();
    let fields = blob.payload.as_object_mut().unwrap();
    assert!(fields.remove("sent_messages").is_some());
    let mut restored = ClaudeAdapter::restore_state(&blob).unwrap();

    feed(&mut restored, &[replay(&first, json!("heron"))]);
    let heron = [ContentBlock::text("heron")];
    assert_eq!(
        messages(&events(&mut restored)),
        [(Some("cmd-1"), &heron[..])]
    );
    restored.handle_command(withdraw("cmd-3", "cmd-2"));
    let (_, request) = written(&mut restored);
    assert_eq!(request["request"]["subtype"], "cancel_async_message");
}
