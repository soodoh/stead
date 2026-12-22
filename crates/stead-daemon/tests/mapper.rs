//! Golden tests for the Harness event mapper. Each file in `golden/mapper/` is one Thread's
//! life as a list of steps: what goes into the mapper, and what that step must produce. A
//! step that produces nothing leaves `entries` and `session` out. Change a file only when the
//! mapping changes on purpose.

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{Value, json};
use stead_daemon::mapper::{MappingState, map_event, process_ended};
use stead_harness::{CommandId, Event};
use stead_protocol::Ulid;
use stead_protocol::thread_log::{ItemId, TurnOutcome};

#[derive(Deserialize)]
struct Step {
    input: Input,
    #[serde(default)]
    entries: Vec<Value>,
    #[serde(default)]
    session: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Input {
    /// One Harness event.
    Event(Event),
    /// Steady accepted a message and wrote its `user_message` item.
    UserMessageAccepted {
        command_id: CommandId,
        item_id: ItemId,
    },
    /// The user asked to interrupt the Turn.
    UserInterrupted,
    /// The Harness's process ended, and the next one will be sent the `kept` commands.
    ProcessEnded {
        outcome: TurnOutcome,
        kept: BTreeSet<CommandId>,
    },
}

/// Runs a golden file's steps in a Thread's first Harness session.
fn golden(name: &str) -> MappingState {
    golden_in_session(0, name)
}

/// Runs a golden file's steps and returns the mapping state they leave. The state goes
/// through its JSON form between steps, as it does through SQLite.
fn golden_in_session(session_index: u32, name: &str) -> MappingState {
    let path: PathBuf = [
        env!("CARGO_MANIFEST_DIR"),
        "tests/golden/mapper",
        &format!("{name}.json"),
    ]
    .iter()
    .collect();
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    let steps: Vec<Step> = serde_json::from_str(&text)
        .unwrap_or_else(|err| panic!("{name}.json doesn't decode: {err}"));

    let mut ids = 0u128;
    let mut new_id = || {
        ids += 1;
        Ulid::from_u128(ids)
    };
    let mut state = MappingState::new(session_index);
    for (number, step) in steps.into_iter().enumerate() {
        let persisted = serde_json::to_string(&state).unwrap();
        let restored: MappingState = serde_json::from_str(&persisted).unwrap();
        assert_eq!(restored, state, "{name}.json step {number}: state changed");
        state = restored;

        let (entries, session) = match step.input {
            Input::Event(event) => {
                let mapped = map_event(state, &event, &mut new_id);
                state = mapped.state;
                (
                    mapped.entries.iter().map(|entry| json!(entry)).collect(),
                    mapped.session.map(|session| json!(session)),
                )
            }
            Input::UserMessageAccepted {
                command_id,
                item_id,
            } => {
                state.user_message_accepted(command_id, item_id);
                (Vec::new(), None)
            }
            Input::UserInterrupted => {
                state.user_interrupted();
                (Vec::new(), None)
            }
            Input::ProcessEnded { outcome, kept } => {
                let mapped = process_ended(state, outcome, &kept, &mut new_id);
                state = mapped.state;
                assert_eq!(mapped.session, None);
                (
                    mapped.entries.iter().map(|entry| json!(entry)).collect(),
                    None,
                )
            }
        };
        assert_eq!(entries, step.entries, "{name}.json step {number}: entries");
        assert_eq!(session, step.session, "{name}.json step {number}: session");
    }
    state
}

#[test]
fn a_session_and_a_streamed_turn() {
    golden("streaming_turn");
}

#[test]
fn an_echoed_user_message_anchors_the_accepted_item_or_makes_its_own() {
    golden("user_messages");
}

#[test]
fn only_an_interruption_the_user_asked_for_has_reason_user() {
    golden("interrupted_turns");
}

#[test]
fn tool_calls_stream_their_output_in_their_scope_and_session() {
    golden_in_session(2, "tool_calls");
}

#[test]
fn unrecognized_events_are_counted_and_stay_out_of_the_log() {
    assert_eq!(golden("unrecognized").unrecognized_count(), 2);
}

#[test]
fn a_process_that_ends_leaves_nothing_open_but_what_the_next_one_will_be_sent() {
    let state = golden("process_ended");
    assert!(!state.is_working());
}
