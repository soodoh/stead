//! Golden tests for the Harness event mapper. Each file in `golden/mapper/` is one Thread's
//! life as a list of steps: what goes into the mapper, and what that step must produce. A
//! step that produces nothing leaves `entries` and `session` out. Change a file only when the
//! mapping changes on purpose.
//!
//! The events ClaudeAdapter is pinned to emit, beside its recordings in `stead-harness`, run
//! through the mapper too, and are checked for properties rather than against golden output.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};
use stead_daemon::mapper::{MappingState, map_event, process_ended};
use stead_harness::{CommandId, Event, EventKind, MessageId, ReasoningId, ToolCallId};
use stead_protocol::thread_log::{
    Entry, EntryBody, HarnessAnchor, ItemId, ItemKind, ItemStatus, Items, Patch, TurnOutcome, fold,
};
use stead_protocol::{Timestamp, Ulid};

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

/// Ids that count up from 1, so that a run's entries come out the same every time.
fn sequential_ids() -> impl FnMut() -> Ulid {
    let mut ids = 0u128;
    move || {
        ids += 1;
        Ulid::from_u128(ids)
    }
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

    let mut new_id = sequential_ids();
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
fn an_echoed_user_message_anchors_the_accepted_item_and_gets_its_turn_or_makes_its_own() {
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

#[test]
fn a_message_no_turn_took_gets_the_next_one_even_if_steady_has_to_write_it() {
    let state = golden("messages_given_up_on");
    assert!(!state.is_working());
}

#[test]
fn a_thread_works_until_the_turn_of_a_message_echoed_between_turns_has_ended() {
    let mut new_id = sequential_ids();
    let mut state = MappingState::new(0);
    let command_id = CommandId::new("command-1");
    state.user_message_accepted(command_id.clone(), ItemId::new("message-1"));
    assert!(state.is_working());

    let echo = Event::new(EventKind::UserMessage {
        command_id: Some(command_id),
        content: Vec::new(),
    });
    let state = map_event(state, &echo, &mut new_id).state;
    assert!(state.is_working());

    let state = process_ended(state, TurnOutcome::Failed, &BTreeSet::new(), &mut new_id).state;
    assert!(!state.is_working());
}

/// The assistant message, reasoning block or tool call an event is about, by the Harness's
/// id for it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum HarnessItem {
    AssistantMessage(MessageId),
    Reasoning(ReasoningId),
    ToolCall(ToolCallId),
}

impl HarnessItem {
    fn of(event: &Event) -> Option<Self> {
        match &event.kind {
            EventKind::AssistantMessageStarted { message_id }
            | EventKind::AssistantTextDelta { message_id, .. }
            | EventKind::AssistantMessageFinished { message_id } => {
                Some(Self::AssistantMessage(message_id.clone()))
            }
            EventKind::ReasoningStarted { reasoning_id }
            | EventKind::ReasoningDelta { reasoning_id, .. }
            | EventKind::ReasoningFinished { reasoning_id } => {
                Some(Self::Reasoning(reasoning_id.clone()))
            }
            EventKind::ToolCallStarted { call_id, .. }
            | EventKind::ToolOutputDelta { call_id, .. }
            | EventKind::ToolCallFinished { call_id, .. } => Some(Self::ToolCall(call_id.clone())),
            _ => None,
        }
    }
}

/// Every `<version>/<scenario>.events.jsonl` beside the Claude recordings.
fn pinned_claude_events() -> Vec<PathBuf> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../stead-harness/fixtures/claude");
    let list = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap_or_else(|err| panic!("{}: {err}", dir.display()))
            .map(|entry| entry.unwrap().path())
            .collect()
    };
    let mut files: Vec<PathBuf> = list(&fixtures)
        .iter()
        .flat_map(|version| list(version))
        .filter(|path| path.to_string_lossy().ends_with(".events.jsonl"))
        .collect();
    files.sort();
    assert!(
        !files.is_empty(),
        "no pinned events in {}",
        fixtures.display()
    );
    files
}

/// Maps one file of pinned events and folds what comes out, checking that every assistant
/// message, reasoning block and tool call gets the first anchor its events carried, that
/// none is left open when its Turn finishes and that no event goes unrecognized.
fn check_pinned_events(path: &Path) {
    let file = path.display();
    let text = std::fs::read_to_string(path).unwrap_or_else(|err| panic!("{file}: {err}"));

    let mut new_id = sequential_ids();
    let mut state = MappingState::new(0);
    let mut items = Items::new();
    let mut seq = 0;
    let mut item_ids = BTreeMap::new();
    let mut anchors = BTreeMap::new();
    // A folded message or reasoning block has no status, so what is open comes from the
    // entries.
    let mut open = BTreeSet::new();
    // Turns are followed from the events, so that a mapper that loses a boundary is caught.
    let mut in_turn = false;
    for (number, line) in text.lines().enumerate() {
        let context = format!("{file} line {}", number + 1);
        let event: Event =
            serde_json::from_str(line).unwrap_or_else(|err| panic!("{context}: {err}"));
        let mapped = map_event(state, &event, &mut new_id);
        state = mapped.state;

        let mut created = None;
        for entry in mapped.entries {
            match &entry.body {
                EntryBody::Create { item } => match item.kind {
                    ItemKind::AssistantMessage { .. }
                    | ItemKind::Reasoning { .. }
                    | ItemKind::ToolCall { .. } => {
                        open.insert(item.id.clone());
                        created = Some(item.id.clone());
                    }
                    _ => {}
                },
                EntryBody::Patch {
                    item_id,
                    patch:
                        Patch::SetStatus {
                            status: ItemStatus::Completed | ItemStatus::Failed,
                        },
                } => {
                    open.remove(item_id);
                }
                EntryBody::Patch { .. } => {}
            }
            seq += 1;
            let entry = Entry {
                seq,
                timestamp: Timestamp::from_unix_millis(0).unwrap(),
                turn_id: entry.turn_id,
                body: entry.body,
            };
            items = fold(items, &entry);
        }
        match event.kind {
            EventKind::TurnStarted => in_turn = true,
            EventKind::TurnFinished { .. } => {
                in_turn = false;
                assert!(open.is_empty(), "{context}: still open: {open:?}");
            }
            _ => {}
        }

        let Some(harness_item) = HarnessItem::of(&event) else {
            continue;
        };
        if let Some(item_id) = created {
            item_ids.insert(harness_item.clone(), item_id);
        }
        let item_id: &ItemId = item_ids
            .get(&harness_item)
            .unwrap_or_else(|| panic!("{context}: no item for {harness_item:?}"));
        if let Some(anchor) = event.anchor {
            anchors
                .entry(item_id.clone())
                .or_insert_with(|| (harness_item, HarnessAnchor::new(anchor.value)));
        }
    }

    for (item_id, (harness_item, anchor)) in anchors {
        let item = items.get(&item_id).unwrap();
        assert_eq!(
            item.anchor,
            Some(anchor),
            "{file}: anchor of {harness_item:?}"
        );
    }
    // A recording may stop in the middle of a Turn, but not leave an item open outside one.
    assert!(open.is_empty() || in_turn, "{file}: still open: {open:?}");
    assert_eq!(state.unrecognized_count(), 0, "{file}: unrecognized events");
}

#[test]
fn the_pinned_claude_events_keep_their_anchors_and_leave_nothing_open() {
    for path in pinned_claude_events() {
        check_pinned_events(&path);
    }
}
