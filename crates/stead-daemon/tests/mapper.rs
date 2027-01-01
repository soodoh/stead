//! Golden tests for the Harness event mapper. Each file in `golden/mapper/` is one Thread's
//! life as a list of steps: what goes into the mapper, and what that step must produce. A
//! step that produces nothing leaves `entries`, `session` and `updates` out. Change a file only
//! when the mapping changes on purpose.
//!
//! The events ClaudeAdapter is pinned to emit, beside its recordings in `stead-harness`, run
//! through the mapper too, and are checked for properties rather than against golden output.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};
use stead_daemon::attachments::ToolImages;
use stead_daemon::mapper::{
    AskedOption, MappedEntry, MappingState, ModeUpdate, ModelUpdate, Resent, StateUpdates,
    map_event, map_event_with_images, map_external_events, process_ended,
};
use stead_harness::{
    AccessLevel, Anchor, Capabilities, Capability, Command, CommandBody, CommandId, ContentBlock,
    Event, EventKind, MessageId, ModelOption, ModelOptionValue, NativeSessionId, ReasoningId,
    ReportedModelOption, SessionEvent, SubagentOutcome, SubagentScope, SwitchCause,
    Timestamp as HarnessTimestamp, ToolCallId, ToolCallStatus, ToolKind, TurnCause,
    TurnOutcome as HarnessOutcome, WithdrawalOutcome,
};
use stead_protocol::codec::MAX_FRAME_LEN;
use stead_protocol::thread::{self as wire, BackgroundWorkReport, ThreadState};
use stead_protocol::thread_log::limit::CUT_MARKER;
use stead_protocol::thread_log::{
    ContentRef, Entry, EntryBody, HarnessAnchor, InterruptReason, Item, ItemId, ItemKind,
    ItemStatus, Items, MessageSender, Origin, Patch, StoredAttachment, ToolAttachment,
    TurnCause as LogTurnCause, TurnOutcome, fold,
};
use stead_protocol::{Timestamp, Ulid};

#[derive(Deserialize)]
struct Step {
    input: Input,
    #[serde(default)]
    entries: Vec<Value>,
    #[serde(default)]
    session: Option<Value>,
    #[serde(default)]
    updates: Option<Value>,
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
        /// Why there was no process at all.
        #[serde(default)]
        problem: Option<String>,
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

        let (entries, session, updates) = match step.input {
            Input::Event(event) => {
                let mapped = map_event(state, &event, &mut new_id);
                state = mapped.state;
                (
                    mapped.entries.iter().map(|entry| json!(entry)).collect(),
                    mapped.session.map(|session| json!(session)),
                    (!mapped.updates.is_empty()).then(|| json!(mapped.updates)),
                )
            }
            Input::UserMessageAccepted {
                command_id,
                item_id,
            } => {
                state.user_message_accepted(command_id, item_id);
                (Vec::new(), None, None)
            }
            Input::UserInterrupted => {
                state.user_interrupted();
                (Vec::new(), None, None)
            }
            Input::ProcessEnded {
                outcome,
                kept,
                problem,
            } => {
                let mapped = process_ended(state, outcome, &kept, problem.as_deref(), &mut new_id);
                state = mapped.state;
                assert_eq!(mapped.session, None);
                (
                    mapped.entries.iter().map(|entry| json!(entry)).collect(),
                    None,
                    (!mapped.updates.is_empty()).then(|| json!(mapped.updates)),
                )
            }
        };
        assert_eq!(entries, step.entries, "{name}.json step {number}: entries");
        assert_eq!(session, step.session, "{name}.json step {number}: session");
        assert_eq!(updates, step.updates, "{name}.json step {number}: updates");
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
fn notices_and_what_kept_a_process_from_starting_are_logged_in_the_session_they_are_of() {
    let state = golden("notices_and_sessions");
    assert_eq!(state.session_index(), 1);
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
fn approvals_and_questions_open_withdraw_and_cancel_on_process_end() {
    let state = golden("approvals_and_questions");
    assert!(!state.has_open_requests());
    assert_eq!(state.thread_state(), ThreadState::Interrupted);
}

#[test]
fn subagents_nest_arbitrarily_preserve_ulid_on_restart_and_synthesize_missing_result() {
    let state = golden("subagents_and_nesting");
    assert!(!state.is_working());
    assert_eq!(state.thread_state(), ThreadState::Idle);
}

#[test]
fn plans_todos_and_context_usage_patch_live_within_a_turn_and_start_fresh_next_turn() {
    let state = golden("plans_todos_and_context");
    assert_eq!(state.thread_state(), ThreadState::Idle);
}

#[test]
fn state_updates_turn_causes_usage_limits_and_background_work_are_tracked_accurately() {
    let state = golden("state_updates_and_background");
    assert_eq!(state.thread_state(), ThreadState::WaitingForReset);
    assert_eq!(
        *state.background_work(),
        BackgroundWorkReport::Reported {
            entries: Vec::new()
        }
    );
}

#[test]
fn oversized_plan_and_todo_patches_are_cut_within_the_frame_limit() {
    use stead_harness::{PlanContent, TodoItem, TodoStatus};

    let mut new_id = sequential_ids();
    let state = MappingState::new(0);
    let state = map_event(
        state,
        &Event::new(EventKind::TurnStarted {
            cause: TurnCause::Message,
        }),
        &mut new_id,
    )
    .state;
    let state = map_event(
        state,
        &Event::new(EventKind::PlanUpdated {
            plan: PlanContent::Markdown {
                text: "initial".to_owned(),
            },
        }),
        &mut new_id,
    )
    .state;
    let long = "\u{1b}".repeat(3 * 1024 * 1024);
    let mapped = map_event(
        state,
        &Event::new(EventKind::PlanUpdated {
            plan: PlanContent::Markdown { text: long },
        }),
        &mut new_id,
    );
    assert_eq!(mapped.entries.len(), 1);
    assert!(json!(mapped.entries[0]).to_string().len() < MAX_FRAME_LEN);

    let state = map_event(
        mapped.state,
        &Event::new(EventKind::TodoUpdated {
            items: vec![TodoItem::new("one", TodoStatus::Pending)],
        }),
        &mut new_id,
    )
    .state;
    let many_todos = (0..100_000)
        .map(|i| TodoItem::new(format!("todo item number {i}"), TodoStatus::Pending))
        .collect();
    let mapped = map_event(
        state,
        &Event::new(EventKind::TodoUpdated { items: many_todos }),
        &mut new_id,
    );
    assert_eq!(mapped.entries.len(), 1);
    assert!(json!(mapped.entries[0]).to_string().len() < MAX_FRAME_LEN);
}

/// The state after `kind`, and what it changes about the Thread besides the log.
fn step(state: MappingState, kind: EventKind) -> (MappingState, StateUpdates) {
    let mapped = map_event(state, &Event::new(kind), sequential_ids());
    (mapped.state, mapped.updates)
}

fn mode(access_level: AccessLevel, plan_mode: bool) -> EventKind {
    EventKind::ModeChanged {
        access_level: Some(access_level),
        plan_mode,
    }
}

fn set_level(level: AccessLevel) -> CommandBody {
    CommandBody::SetAccessLevel { level }
}

fn mode_update(access_level: Option<wire::AccessLevel>, plan_mode: Option<bool>) -> StateUpdates {
    StateUpdates {
        mode: Some(ModeUpdate {
            access_level,
            plan_mode,
        }),
        ..StateUpdates::default()
    }
}

#[test]
fn how_a_harness_started_does_not_undo_the_changes_it_was_asked_for() {
    use wire::AccessLevel::{AutoAcceptEdits, Supervised};

    let mut state = MappingState::new(0);
    state.expect_change(&CommandBody::SetPlanMode { enabled: true });
    state.expect_change(&set_level(AccessLevel::AutoAcceptEdits));

    let (state, updates) = step(state, mode(AccessLevel::Supervised, false));
    assert_eq!(updates, StateUpdates::default());
    // It has carried out the first of the two.
    let (state, updates) = step(state, mode(AccessLevel::AutoAcceptEdits, false));
    assert_eq!(updates, mode_update(Some(AutoAcceptEdits), None));
    let (state, updates) = step(state, mode(AccessLevel::AutoAcceptEdits, true));
    assert_eq!(updates, mode_update(Some(AutoAcceptEdits), Some(true)));
    // Nothing is awaited any more, so this is a change of its own.
    let (_, updates) = step(state, mode(AccessLevel::Supervised, false));
    assert_eq!(updates, mode_update(Some(Supervised), Some(false)));
}

#[test]
fn a_level_the_harness_refused_or_swapped_for_another_gives_way_to_the_one_in_force() {
    use wire::AccessLevel::{FullAccess, Supervised};

    let (mut state, _) = step(MappingState::new(0), mode(AccessLevel::FullAccess, false));
    // It says again what holds.
    state.expect_change(&set_level(AccessLevel::Auto));
    let (mut state, updates) = step(state, mode(AccessLevel::FullAccess, false));
    assert_eq!(updates, mode_update(Some(FullAccess), Some(false)));

    state.expect_change(&set_level(AccessLevel::Auto));
    let (_, updates) = step(state, mode(AccessLevel::Supervised, false));
    assert_eq!(updates, mode_update(Some(Supervised), Some(false)));
}

#[test]
fn the_options_of_the_last_model_are_left_out_while_the_model_changes() {
    let model = |model: &str| EventKind::ModelChanged {
        model: model.to_owned(),
        effort: None,
    };
    let options = |value: bool| {
        vec![ReportedModelOption {
            option: ModelOption {
                id: "fast".to_owned(),
                name: "Fast mode".to_owned(),
                description: String::new(),
                category: Some("speed".to_owned()),
                choices: Vec::new(),
            },
            value: ModelOptionValue::Switch(value),
            held_back: None,
        }]
    };
    let report = |value| EventKind::ModelOptionsChanged {
        options: options(value),
    };
    let set_model = |model: &str| CommandBody::SetModel {
        model: model.to_owned(),
    };

    let reported = |updates: StateUpdates| updates.model_options.map(|update| update.options);

    let (state, updates) = step(MappingState::new(0), report(false));
    assert_eq!(reported(updates), Some(options(false)));
    let (mut state, _) = step(state, model("large"));
    state.expect_change(&set_model("small"));
    let (state, updates) = step(state, report(true));
    assert_eq!(updates, StateUpdates::default());
    let (state, _) = step(state, model("claude-small"));
    let (mut state, updates) = step(state, report(true));
    assert_eq!(reported(updates), Some(options(true)));
    // The Harness answers a change to the model that it has already, too.
    state.expect_change(&set_model("claude-small"));
    let (state, updates) = step(state, report(true));
    assert_eq!(updates, StateUpdates::default());
    let (state, _) = step(state, model("claude-small"));
    let (state, updates) = step(state, report(false));
    assert_eq!(reported(updates), Some(options(false)));

    // What a Subagent runs on isn't the Thread's.
    let scoped = Event::new(report(true)).with_scope(SubagentScope::new("s1"));
    let mapped = map_event(state, &scoped, sequential_ids());
    assert_eq!(mapped.updates, StateUpdates::default());
}

#[test]
fn options_wait_for_the_last_of_several_model_changes() {
    let model = |model: &str| EventKind::ModelChanged {
        model: model.to_owned(),
        effort: None,
    };
    let report = || EventKind::ModelOptionsChanged {
        options: Vec::new(),
    };
    let set_model = |model: &str| CommandBody::SetModel {
        model: model.to_owned(),
    };
    let (state, _) = step(MappingState::new(0), model("big"));
    let (mut state, _) = step(state, report());
    for asked in ["small", "big", "tiny"] {
        state.expect_change(&set_model(asked));
    }
    // Each is answered in turn, by the name that the Harness has for it.
    for answered in ["small-1", "big"] {
        let (next, updates) = step(state, model(answered));
        assert_eq!(updates, StateUpdates::default(), "{answered}");
        let (next, updates) = step(next, report());
        assert_eq!(updates, StateUpdates::default(), "{answered}");
        assert!(next.options().holds_prompts());
        state = next;
    }
    let (state, updates) = step(state, model("tiny-1"));
    assert_eq!(updates, StateUpdates::default());
    assert!(state.options().holds_prompts());
    let (state, updates) = step(state, report());
    assert!(updates.model_options.unwrap().is_answer);
    assert!(!state.options().holds_prompts());
}

#[test]
fn a_speed_set_back_while_the_model_changes_is_still_told() {
    let model = |model: &str| EventKind::ModelChanged {
        model: model.to_owned(),
        effort: None,
    };
    let report = |fast: bool| EventKind::ModelOptionsChanged {
        options: vec![ReportedModelOption {
            option: ModelOption {
                id: "fast".to_owned(),
                name: "Fast mode".to_owned(),
                description: String::new(),
                category: Some("speed".to_owned()),
                choices: Vec::new(),
            },
            value: ModelOptionValue::Switch(fast),
            held_back: None,
        }],
    };
    let (state, _) = step(MappingState::new(0), model("big"));
    let (mut state, _) = step(state, report(true));
    let asked = AskedOption {
        option: "fast".to_owned(),
        value: ModelOptionValue::Switch(false),
        instead_of: Some(ModelOptionValue::Switch(true)),
    };
    state.options_mut().ask(asked.clone());
    assert!(state.options().holds_steers());
    state.expect_change(&CommandBody::SetModel {
        model: "small".to_owned(),
    });
    let (state, updates) = step(state, report(false));
    assert_eq!(updates, StateUpdates::default());
    assert!(!state.options().holds_steers() && state.options().holds_prompts());
    let (state, _) = step(state, model("small"));
    let (state, updates) = step(state, report(false));
    assert_eq!(updates.model_options.unwrap().set_back_before, [asked]);
    assert!(!state.options().holds_prompts());
}

#[test]
fn a_report_answers_the_changes_that_steady_asked_for_in_order() {
    let report = |deep: bool, loud: bool| {
        let option = |id: &str, value| ReportedModelOption {
            option: ModelOption {
                id: id.to_owned(),
                name: id.to_owned(),
                description: String::new(),
                category: None,
                choices: Vec::new(),
            },
            value: ModelOptionValue::Switch(value),
            held_back: None,
        };
        EventKind::ModelOptionsChanged {
            options: vec![option("deep", deep), option("loud", loud)],
        }
    };
    let set = |id: &str, value| CommandBody::SetModelOption {
        option: id.to_owned(),
        value: ModelOptionValue::Switch(value),
    };
    // What a report answers, and whether it counts as an answer.
    let answers = |updates: StateUpdates| {
        let update = updates.model_options.unwrap();
        let answered = update.answered.into_iter().map(|asked| asked.option);
        (answered.collect::<Vec<_>>(), update.is_answer)
    };
    let none = || Vec::<String>::new();

    let mut state = MappingState::new(0);
    for change in [
        set("deep", true),
        set("deep", false),
        set("deep", true),
        set("loud", true),
    ] {
        state.expect_change(&change);
    }
    // The first one says how the process started.
    let (state, updates) = step(state, report(false, false));
    assert_eq!(answers(updates), (none(), true));
    let deep = || vec!["deep".to_owned()];
    let (state, updates) = step(state, report(true, false));
    assert_eq!(answers(updates), (deep(), true));
    let (state, updates) = step(state, report(false, false));
    assert_eq!(answers(updates), (deep(), true));
    let (state, updates) = step(state, report(true, false));
    assert_eq!(answers(updates), (deep(), true));
    // The Harness changes something else by itself before it gets to the last.
    let (state, updates) = step(state, report(false, false));
    assert_eq!(answers(updates), (none(), false));
    // It refuses, and says again what holds.
    let (state, updates) = step(state, report(false, false));
    assert_eq!(answers(updates), (vec!["loud".to_owned()], true));
    let (_, updates) = step(state, report(true, true));
    assert_eq!(answers(updates), (none(), false));
}

/// A report of these switches, of which `fast` is a speed.
fn switches(values: &[(&str, bool)]) -> EventKind {
    let option = |(id, value): &(&str, bool)| ReportedModelOption {
        option: ModelOption {
            id: (*id).to_owned(),
            name: (*id).to_owned(),
            description: String::new(),
            category: (*id == "fast").then(|| "speed".to_owned()),
            choices: Vec::new(),
        },
        value: ModelOptionValue::Switch(*value),
        held_back: None,
    };
    EventKind::ModelOptionsChanged {
        options: values.iter().map(option).collect(),
    }
}

fn set_switch(id: &str, value: bool) -> CommandBody {
    CommandBody::SetModelOption {
        option: id.to_owned(),
        value: ModelOptionValue::Switch(value),
    }
}

fn runs_model(model: &str) -> EventKind {
    EventKind::ModelChanged {
        model: model.to_owned(),
        effort: None,
    }
}

fn set_model(model: &str) -> CommandBody {
    CommandBody::SetModel {
        model: model.to_owned(),
    }
}

/// The options whose changes a report answers, and the ones with a change still to be answered.
fn settled_by(updates: StateUpdates) -> (Vec<String>, Vec<String>) {
    let update = updates.model_options.unwrap();
    let answered = update.answered.into_iter().map(|asked| asked.option);
    (answered.collect(), update.unsettled.into_iter().collect())
}

#[test]
fn the_refusal_of_an_option_that_the_model_lacks_is_not_that_of_the_next_one() {
    let fast = || vec!["fast".to_owned()];
    let mut state = MappingState::new(0);
    state.expect_change(&set_switch("deep", true));
    state.expect_change(&set_switch("fast", true));
    let (state, updates) = step(state, switches(&[("fast", false)]));
    assert_eq!(settled_by(updates), (vec![], fast()));
    // This one is about `deep`.
    let (state, updates) = step(state, switches(&[("fast", false)]));
    assert_eq!(settled_by(updates), (vec!["deep".to_owned()], fast()));
    let (_, updates) = step(state, switches(&[("fast", true)]));
    assert_eq!(settled_by(updates), (fast(), vec![]));

    // A speed that the model lacks holds no message back, and its answer still counts.
    let (mut state, _) = step(
        MappingState::new(0),
        switches(&[("fast", true), ("deep", false)]),
    );
    state.options_mut().ask(AskedOption {
        option: "fast".to_owned(),
        value: ModelOptionValue::Switch(false),
        instead_of: Some(ModelOptionValue::Switch(true)),
    });
    state.expect_change(&set_switch("deep", true));
    assert!(state.options().holds_prompts() && state.options().holds_steers());
    let (state, _) = step(state, runs_model("small"));
    let (state, _) = step(state, runs_model("tiny"));
    let (state, updates) = step(state, switches(&[("deep", false)]));
    assert_eq!(settled_by(updates), (vec![], vec!["deep".to_owned()]));
    assert!(!state.options().holds_prompts() && !state.options().holds_steers());
    let (_, updates) = step(state, switches(&[("deep", false)]));
    assert_eq!(settled_by(updates), (fast(), vec!["deep".to_owned()]));
}

#[test]
fn the_report_after_a_change_of_model_answers_no_change_of_an_option() {
    // The Harness refuses the model, or has another name for the one that it runs.
    for asked in ["small", "large"] {
        for (option, value) in [("deep", true), ("fast", false)] {
            let before = || switches(&[("deep", false), ("fast", true)]);
            let (state, _) = step(MappingState::new(0), runs_model("claude-large"));
            let (mut state, _) = step(state, before());
            state.expect_change(&set_model(asked));
            state.expect_change(&set_switch(option, value));
            let (state, _) = step(state, runs_model("claude-large"));
            let (state, updates) = step(state, before());
            let option = || vec![option.to_owned()];
            assert_eq!(settled_by(updates), (vec![], option()));
            assert_eq!(state.options().holds_prompts(), option() == ["fast"]);
            let after = match value {
                true => switches(&[("deep", true), ("fast", true)]),
                false => switches(&[("deep", false), ("fast", false)]),
            };
            let (state, updates) = step(state, after);
            assert_eq!(settled_by(updates), (option(), vec![]));
            assert!(!state.options().holds_prompts());
        }
    }
}

fn runs_model_at(model: &str, effort: &str) -> EventKind {
    EventKind::ModelChanged {
        model: model.to_owned(),
        effort: Some(effort.to_owned()),
    }
}

fn set_effort(effort: &str) -> CommandBody {
    CommandBody::SetEffort {
        effort: effort.to_owned(),
    }
}

#[test]
fn the_answer_to_a_change_of_effort_is_not_that_to_a_change_of_model() {
    let large = |fast: bool| switches(&[("fast", fast)]);
    let small = |tier: bool| switches(&[("fast", false), ("tier", tier)]);
    // The Harness carries the change of effort out, or refuses it.
    for effort in ["high", "low"] {
        let (state, _) = step(MappingState::new(0), runs_model_at("large", "low"));
        let (mut state, _) = step(state, large(true));
        for change in [
            set_effort("high"),
            set_switch("fast", false),
            set_model("small"),
            set_switch("tier", true),
        ] {
            state.expect_change(&change);
        }
        let (state, updates) = step(state, runs_model_at("large", effort));
        assert_eq!(updates, StateUpdates::default());
        assert!(state.options().holds_prompts());
        // Only the next model has `tier`, so nothing may come of this one but its answer.
        let (state, updates) = step(state, large(false));
        assert_eq!(updates, StateUpdates::default());
        assert!(state.options().holds_prompts());
        let (state, updates) = step(state, runs_model_at("small", effort));
        assert_eq!(updates, StateUpdates::default());
        assert!(state.options().holds_prompts());
        let tier = || vec!["tier".to_owned()];
        let (state, updates) = step(state, small(false));
        assert_eq!(settled_by(updates), (vec![], tier()));
        assert!(!state.options().holds_prompts());
        let (state, updates) = step(state, small(true));
        assert_eq!(settled_by(updates), (tier(), vec![]));
        assert!(!state.options().holds_prompts());
    }
}

#[test]
fn a_refused_model_is_not_the_answer_to_the_change_back() {
    let report = |fast: bool| switches(&[("fast", fast)]);
    // The effort can change in between, before the change back is answered.
    for effort in [None, Some("high")] {
        let (state, _) = step(MappingState::new(0), runs_model_at("large", "low"));
        let (mut state, _) = step(state, report(true));
        state.expect_change(&set_model("small"));
        if let Some(effort) = effort {
            state.expect_change(&set_effort(effort));
        }
        state.expect_change(&set_model("large"));
        state.expect_change(&set_switch("fast", false));

        let (state, updates) = step(state, runs_model_at("large", "low"));
        assert_eq!(updates, StateUpdates::default());
        let (mut state, updates) = step(state, report(true));
        assert_eq!(updates, StateUpdates::default());
        assert!(state.options().holds_prompts());
        if let Some(effort) = effort {
            let (next, updates) = step(state, runs_model_at("large", effort));
            assert_eq!(updates, StateUpdates::default());
            assert!(next.options().holds_prompts());
            state = next;
        }

        let (state, updates) = step(state, runs_model_at("large", effort.unwrap_or("low")));
        assert_eq!(updates, StateUpdates::default());
        assert!(state.options().holds_prompts());
        let fast = || vec!["fast".to_owned()];
        let (state, updates) = step(state, report(true));
        assert_eq!(settled_by(updates), (vec![], fast()));
        assert!(state.options().holds_prompts());
        let (state, updates) = step(state, report(false));
        assert_eq!(settled_by(updates), (fast(), vec![]));
        assert!(!state.options().holds_prompts());
    }
}

#[test]
fn an_option_is_answered_while_an_earlier_answer_names_the_next_model_already() {
    let report = |fast: bool| switches(&[("fast", fast)]);
    // The Harness reads the first two changes before it answers either, and refuses to set `fast`,
    // or does it.
    for (first, effort) in [(set_effort("high"), "high"), (set_model("small"), "low")] {
        for now in [true, false] {
            let (state, _) = step(MappingState::new(0), runs_model_at("large", "low"));
            let (mut state, _) = step(state, report(true));
            for change in [&first, &set_model("tiny"), &set_switch("fast", false)] {
                state.expect_change(change);
            }
            let mut answers = vec![runs_model_at("tiny", effort)];
            if matches!(first, CommandBody::SetModel { .. }) {
                answers.push(report(true));
            }
            answers.extend([report(now), runs_model_at("tiny", effort)]);
            for answer in answers {
                let (next, updates) = step(state, answer);
                assert_eq!(updates, StateUpdates::default(), "{first:?}");
                assert!(next.options().holds_prompts(), "{first:?}");
                state = next;
            }
            let (state, updates) = step(state, report(now));
            assert_eq!(settled_by(updates), (vec![], vec![]), "{first:?}");
            assert!(!state.options().holds_prompts(), "{first:?}");
            // Whatever comes next is the Harness's own.
            let (_, updates) = step(state, report(!now));
            assert!(!updates.model_options.unwrap().is_answer, "{first:?}");
        }
    }
}

#[test]
fn a_speed_that_was_not_set_back_is_looked_at_again_only_for_another_model() {
    let report = || switches(&[("fast", true)]);
    let refused = |state: &MappingState| !state.options().refused.is_empty();
    let start = |events: Vec<EventKind>, changes: &[CommandBody]| {
        let mut state = MappingState::new(0);
        for event in events {
            state = step(state, event).0;
        }
        let fast = ModelOptionValue::Switch(true);
        let not_set_back = &mut state.options_mut().refused;
        not_set_back.insert("fast".to_owned(), fast);
        for change in changes {
            state.expect_change(change);
        }
        state
    };
    let effort_and_model = [set_effort("high"), set_model("small")];

    // The answer to the change of effort names the next model already. It can be the first that says
    // which model the process runs.
    for events in [
        vec![report()],
        vec![runs_model_at("large", "low"), report()],
    ] {
        let state = start(events, &effort_and_model);
        let (state, _) = step(state, runs_model_at("small", "high"));
        let (state, _) = step(state, runs_model_at("small", "high"));
        assert!(!refused(&state));
        let (_, updates) = step(state, report());
        assert_eq!(settled_by(updates), (vec![], vec![]));
    }

    // The model stays the same: only the effort changes, or the Harness refuses the other model.
    let state = start(vec![report()], &effort_and_model[..1]);
    let (state, _) = step(state, runs_model_at("large", "high"));
    assert!(refused(&state));
    let events = vec![runs_model_at("large", "low"), report()];
    let state = start(events, &effort_and_model);
    let (state, _) = step(state, runs_model_at("large", "high"));
    let (state, _) = step(state, runs_model_at("large", "high"));
    assert!(refused(&state));
}

#[test]
fn an_effort_that_comes_with_another_model_is_not_the_threads_while_one_is_asked_for() {
    let (state, _) = step(MappingState::new(0), runs_model_at("large", "low"));
    let (mut state, _) = step(state, switches(&[]));
    state.expect_change(&set_model("small"));
    state.expect_change(&set_effort("high"));
    for effort in ["medium", "high"] {
        let (next, updates) = step(state, runs_model_at("small", effort));
        assert_eq!(updates, StateUpdates::default());
        state = next;
    }
    // Any other is the Harness's own again.
    let (_, updates) = step(state, runs_model_at("tiny", "max"));
    let changed = ModelUpdate {
        model: Some("tiny".to_owned()),
        effort: Some(Some("max".to_owned())),
    };
    assert_eq!(updates.model, Some(changed));
}

#[test]
fn a_change_of_an_option_can_be_answered_before_the_change_of_model_is_reported() {
    // The report is about the next model already, which differs in something else too.
    for next in [vec![("fast", true), ("loud", true)], vec![("fast", true)]] {
        let (state, _) = step(MappingState::new(0), runs_model("large"));
        let (mut state, _) = step(state, switches(&[("fast", true), ("loud", false)]));
        state.expect_change(&set_model("small"));
        state.expect_change(&set_switch("fast", false));
        let (state, updates) = step(state, switches(&next));
        assert_eq!(updates, StateUpdates::default());
        let (state, _) = step(state, runs_model("small"));
        let (state, updates) = step(state, switches(&next));
        // Nothing is left to come, so no message waits for it.
        assert_eq!(settled_by(updates), (vec![], vec![]));
        assert!(!state.options().holds_prompts());
    }
}

#[test]
fn a_model_change_without_an_answer_does_not_take_the_next_ones() {
    // Only a Harness that has reported options is sure to answer each change of model.
    let (mut state, _) = step(MappingState::new(0), runs_model("claude-haiku"));
    state.expect_change(&set_model("broken"));
    state.expect_change(&set_model("opus"));
    let (state, updates) = step(state, runs_model("claude-opus"));
    assert_eq!(updates, StateUpdates::default());
    let (_, updates) = step(state, runs_model("claude-sonnet"));
    let changed = updates.model.and_then(|update| update.model);
    assert_eq!(changed.as_deref(), Some("claude-sonnet"));
}

#[test]
fn only_a_model_the_harness_changed_to_by_itself_is_the_threads() {
    let model = |model: &str, effort: Option<&str>| EventKind::ModelChanged {
        model: model.to_owned(),
        effort: effort.map(str::to_owned),
    };
    let quiet = StateUpdates::default();

    // Claude first says which model it runs once the effort is changed, by its full name.
    let mut state = MappingState::new(0);
    state.expect_change(&CommandBody::SetEffort {
        effort: "low".to_owned(),
    });
    let (mut state, updates) = step(state, model("claude-opus-5-6", Some("low")));
    assert_eq!(updates, quiet);
    state.expect_change(&CommandBody::SetEffort {
        effort: "high".to_owned(),
    });
    let (mut state, updates) = step(state, model("claude-opus-5-6", Some("high")));
    assert_eq!(updates, quiet);
    // The Thread keeps the alias that it was given.
    state.expect_change(&CommandBody::SetModel {
        model: "haiku".to_owned(),
    });
    let (state, updates) = step(state, model("claude-haiku-5-5", Some("high")));
    assert_eq!(updates, quiet);

    let (_, updates) = step(state, model("claude-sonnet-5-6", None));
    let changed = ModelUpdate {
        model: Some("claude-sonnet-5-6".to_owned()),
        effort: Some(None),
    };
    assert_eq!(updates.model, Some(changed));
}

#[test]
fn a_subagent_given_more_work_in_a_later_turn_stays_where_it_was() {
    let mut new_id = sequential_ids();
    let mut state = MappingState::new(0);
    let mut items = Items::new();
    let mut seq = 0;
    let mut feed = |kind: EventKind, scope: Option<&str>, anchor: Option<&str>| {
        let mut event = Event::new(kind);
        event.scope = scope.map(SubagentScope::new);
        event.anchor = anchor.map(Anchor::claude_uuid);
        let mapped = map_event(std::mem::take(&mut state), &event, &mut new_id);
        state = mapped.state;
        for entry in mapped.entries {
            seq += 1;
            let entry = Entry {
                seq,
                timestamp: Timestamp::from_unix_millis(0).unwrap(),
                turn_id: entry.turn_id,
                body: entry.body,
            };
            items = fold(std::mem::take(&mut items), &entry);
        }
        let is_subagent = |item: &&Item| matches!(item.kind, ItemKind::SubagentStarted { .. });
        items.as_slice().iter().find(is_subagent).cloned()
    };
    let turn = || EventKind::TurnStarted {
        cause: TurnCause::Message,
    };
    let end = || EventKind::TurnFinished {
        outcome: HarnessOutcome::Completed,
    };
    let start = |call: &str| EventKind::SubagentStarted {
        subagent: SubagentScope::new("s1"),
        call_id: Some(ToolCallId::new(call)),
        description: "count".to_owned(),
        agent_type: None,
        prompt: None,
    };
    let status = |item: &Item| match item.kind {
        ItemKind::SubagentStarted { status, .. } => status,
        _ => unreachable!(),
    };

    feed(turn(), None, None);
    let first = feed(start("c1"), None, Some("a-1")).unwrap();
    let stopped = EventKind::SubagentFinished {
        subagent: SubagentScope::new("s1"),
        outcome: SubagentOutcome::Stopped,
        result: None,
    };
    feed(stopped, None, None);
    feed(end(), None, None);
    // Learning its model late doesn't change how it ended.
    let model = EventKind::ModelChanged {
        model: "claude-haiku-5-5".to_owned(),
        effort: None,
    };
    let ended = feed(model, Some("s1"), None).unwrap();
    assert_eq!(status(&ended), ItemStatus::Stopped);

    feed(turn(), None, None);
    let again = feed(start("c2"), None, Some("a-2")).unwrap();
    assert_eq!(status(&again), ItemStatus::InProgress);
    assert_eq!(
        (&again.id, &again.turn_id, &again.anchor),
        (&first.id, &first.turn_id, &first.anchor)
    );
    assert!(first.turn_id.is_some() && first.anchor.is_some());
}

#[test]
fn what_another_program_wrote_does_not_end_the_subagents_that_run() {
    let mut new_id = sequential_ids();
    let start = EventKind::SubagentStarted {
        subagent: SubagentScope::new("s1"),
        call_id: None,
        description: "count".to_owned(),
        agent_type: None,
        prompt: None,
    };
    let state = map_event(MappingState::new(0), &Event::new(start), &mut new_id).state;
    let now = Timestamp::from_unix_millis(0).unwrap();
    let event = |kind| SessionEvent {
        event: Event::new(kind),
        timestamp: None,
    };
    let unknown = EventKind::Unrecognized {
        wire_type: None,
        raw: Value::Null,
    };
    let mapped = map_external_events(
        state,
        &[event(unknown)],
        &ToolImages::default(),
        now,
        &mut new_id,
    );
    assert_eq!(mapped.entries, []);

    let hello = EventKind::UserMessage {
        command_id: None,
        content: vec![ContentBlock::text("Hello")],
    };
    let mapped = map_external_events(
        mapped.state,
        &[event(hello)],
        &ToolImages::default(),
        now,
        &mut new_id,
    );
    let is_status = |entry: &stead_daemon::mapper::ExternalEntry| {
        matches!(
            entry.body,
            EntryBody::Patch {
                patch: Patch::SetStatus { .. },
                ..
            }
        )
    };
    assert!(!mapped.entries.is_empty() && !mapped.entries.iter().any(is_status));
    assert!(mapped.state.is_subagent_running(&SubagentScope::new("s1")));
}

#[test]
fn only_a_blocking_question_makes_the_thread_wait_on_the_user() {
    use stead_harness::request::{Question, QuestionId, RequestId};

    let mut new_id = sequential_ids();
    let state = map_event(
        MappingState::new(0),
        &Event::new(EventKind::TurnStarted {
            cause: TurnCause::Message,
        }),
        &mut new_id,
    )
    .state;
    let non_blocking = map_event(
        state,
        &Event::new(EventKind::QuestionAsked {
            request_id: RequestId::new("q-async"),
            call_id: None,
            questions: vec![Question {
                id: QuestionId::new("q1"),
                header: None,
                text: "Optional?".to_owned(),
                options: Vec::new(),
                multi_select: false,
                free_text: true,
                required: false,
                default: None,
                min_selected: None,
                max_selected: None,
            }],
            blocking: false,
        }),
        &mut new_id,
    )
    .state;
    assert!(non_blocking.has_open_requests());
    assert!(!non_blocking.has_blocking_request());
    assert_eq!(non_blocking.thread_state(), ThreadState::Working);

    let blocking = map_event(
        non_blocking,
        &Event::new(EventKind::QuestionAsked {
            request_id: RequestId::new("q-block"),
            call_id: None,
            questions: vec![Question {
                id: QuestionId::new("q2"),
                header: None,
                text: "Required?".to_owned(),
                options: Vec::new(),
                multi_select: false,
                free_text: true,
                required: true,
                default: None,
                min_selected: None,
                max_selected: None,
            }],
            blocking: true,
        }),
        &mut new_id,
    )
    .state;
    assert!(blocking.has_blocking_request());
    assert_eq!(blocking.thread_state(), ThreadState::WaitingOnUser);
}

#[test]
fn a_thread_works_while_a_message_echoed_between_turns_has_no_turn() {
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

    let state = process_ended(
        state,
        TurnOutcome::Failed,
        &BTreeSet::new(),
        None,
        &mut new_id,
    )
    .state;
    assert!(!state.is_working());
}

/// A Thread whose Turn runs, on a Harness that does or doesn't say when the agent reads a steer.
fn in_a_turn(reports_reads: bool, new_id: &mut impl FnMut() -> Ulid) -> MappingState {
    let mut capabilities = Capabilities::empty();
    if reports_reads {
        capabilities.insert(Capability::ReportsSteerRead);
    }
    let session = EventKind::SessionStarted {
        session_id: NativeSessionId::new("session"),
        harness_version: None,
        capabilities,
    };
    let started = EventKind::TurnStarted {
        cause: TurnCause::Message,
    };
    let state = map_event(MappingState::new(0), &Event::new(session), &mut *new_id).state;
    map_event(state, &Event::new(started), new_id).state
}

/// The patches among what the mapper wrote, with the items they are for.
fn patches(entries: &[stead_daemon::mapper::MappedEntry]) -> Vec<(&str, &Patch)> {
    let patches = entries.iter().filter_map(|entry| match &entry.body {
        EntryBody::Patch { item_id, patch } => Some((item_id.as_str(), patch)),
        EntryBody::Create { .. } => None,
    });
    patches.collect()
}

fn echo(command_id: &str) -> Event {
    Event::new(EventKind::UserMessage {
        command_id: Some(CommandId::new(command_id)),
        content: Vec::new(),
    })
}

#[test]
fn a_steer_counts_as_read_when_the_turn_ends_if_the_harness_never_says_so() {
    for reports_reads in [true, false] {
        let mut new_id = sequential_ids();
        let mut state = in_a_turn(reports_reads, &mut new_id);
        let turn_id = state.current_turn_id().unwrap().clone();
        let read = Patch::SetTurn { turn_id };
        // The message that the Turn is for isn't a steer.
        state.user_message_accepted(CommandId::new("a"), ItemId::new("opening"));
        let opened = map_event(state, &echo("a"), &mut new_id);
        assert_eq!(patches(&opened.entries), [("opening", &read)]);
        let mut state = opened.state;
        state.user_message_accepted(CommandId::new("c"), ItemId::new("steer"));

        let echoed = map_event(state, &echo("c"), &mut new_id);
        let finished = Event::new(EventKind::TurnFinished {
            outcome: HarnessOutcome::Completed,
        });
        let ended = map_event(echoed.state, &finished, &mut new_id);
        let (at_once, at_the_end) = (patches(&echoed.entries), patches(&ended.entries));
        if reports_reads {
            assert_eq!(at_once, [("steer", &read)]);
            assert_eq!(at_the_end, []);
        } else {
            assert_eq!(at_once, []);
            assert_eq!(at_the_end, [("steer", &read)]);
            // It comes before the end of its Turn.
            assert!(matches!(ended.entries[0].body, EntryBody::Patch { .. }));
        }
        assert_eq!(ended.state.thread_state(), ThreadState::Idle);
    }
}

#[test]
fn a_message_that_the_harness_gives_back_ends_once() {
    let mut new_id = sequential_ids();
    let mut state = in_a_turn(true, &mut new_id);
    state.user_message_accepted(CommandId::new("c"), ItemId::new("steer"));
    state.withdraw(CommandId::new("c"));
    let withdrawn = |outcome| {
        Event::new(EventKind::SteerWithdrawalFinished {
            steer: CommandId::new("c"),
            outcome,
        })
    };
    let given_back = withdrawn(WithdrawalOutcome::Withdrawn);
    let mapped = map_event(state, &given_back, &mut new_id);
    assert_eq!(patches(&mapped.entries), [("steer", &Patch::Withdraw)]);
    assert_eq!(mapped.updates.withdrawn, [CommandId::new("c")]);
    // Any later outcome is about nothing.
    for outcome in [WithdrawalOutcome::AlreadyRead, WithdrawalOutcome::Withdrawn] {
        let late = map_event(mapped.state.clone(), &withdrawn(outcome), &mut new_id);
        assert_eq!(late.entries, []);
        assert_eq!(late.state, mapped.state);
    }
}

#[test]
fn a_withdrawal_that_the_process_never_answered_counts_unless_the_message_was_read() {
    for was_read in [false, true] {
        let mut new_id = sequential_ids();
        let mut state = in_a_turn(true, &mut new_id);
        state.user_message_accepted(CommandId::new("c"), ItemId::new("steer"));
        state.withdraw(CommandId::new("c"));
        if was_read {
            let too_late = Event::new(EventKind::SteerWithdrawalFinished {
                steer: CommandId::new("c"),
                outcome: WithdrawalOutcome::AlreadyRead,
            });
            let mapped = map_event(state, &too_late, &mut new_id);
            // Its echo, which names its Turn, is still to come.
            assert_eq!(mapped.entries, []);
            state = mapped.state;
        }
        let ended = process_ended(
            state,
            TurnOutcome::Failed,
            &BTreeSet::new(),
            None,
            &mut new_id,
        );
        let patches = patches(&ended.entries);
        let is_withdrawn = patches.contains(&("steer", &Patch::Withdraw));
        assert_eq!(is_withdrawn, !was_read, "{patches:?}");
        assert_eq!(patches.len(), 1);
        assert!(ended.updates.withdrawal_settled);
        assert!(!ended.state.is_working());
    }
}

#[test]
fn what_a_stopped_thread_did_counts_as_interrupted_by_the_user() {
    let mut new_id = sequential_ids();
    let mut state = in_a_turn(true, &mut new_id);
    let subagent = EventKind::SubagentStarted {
        subagent: SubagentScope::new("s"),
        call_id: None,
        description: "Review".to_owned(),
        agent_type: None,
        prompt: None,
    };
    state = map_event(state, &Event::new(subagent), &mut new_id).state;
    state.stop();
    // The adapter reports what its process left open.
    let failed = |error: &str| error.to_owned();
    let subagent_ended = EventKind::SubagentFinished {
        subagent: SubagentScope::new("s"),
        outcome: SubagentOutcome::Failed {
            error: failed("ended"),
        },
        result: None,
    };
    let mapped = map_event(state, &Event::new(subagent_ended), &mut new_id);
    let stopped = Patch::SetStatus {
        status: ItemStatus::Stopped,
    };
    assert_eq!(patches(&mapped.entries)[0].1, &stopped);
    let turn_ended = EventKind::TurnFinished {
        outcome: HarnessOutcome::Failed {
            error: failed("ended"),
        },
    };
    let mapped = map_event(mapped.state, &Event::new(turn_ended), &mut new_id);
    assert_eq!(mapped.state.thread_state(), ThreadState::Interrupted);
    let ended = process_ended(
        mapped.state,
        TurnOutcome::Failed,
        &BTreeSet::new(),
        None,
        &mut new_id,
    );
    assert!(!ended.state.is_stopping());
}

#[test]
fn the_messages_that_wait_go_along_to_the_next_session() {
    let mut state = golden("notices_and_sessions");
    let message = Command::prompt_text(CommandId::new("command-2"), "Hi");
    state.user_message_accepted(message.id.clone(), ItemId::new("message-2"));
    state.user_interrupted();
    assert!(state.is_between_turns(std::slice::from_ref(&message)));
    assert!(!state.is_between_turns(&[]), "the Harness has it");

    let state = state.into_next_session();
    assert_eq!(state.session_index(), 2);
    assert!(state.is_working());
    let mut new_id = sequential_ids();
    let started = map_event(
        state,
        &Event::new(EventKind::TurnStarted {
            cause: TurnCause::Message,
        }),
        &mut new_id,
    )
    .state;
    assert!(!started.is_between_turns(std::slice::from_ref(&message)));
    let interrupted = Event::new(EventKind::TurnFinished {
        outcome: HarnessOutcome::Interrupted,
    });
    let mapped = map_event(started, &interrupted, &mut new_id);
    let EntryBody::Create { item } = &mapped.entries[0].body else {
        panic!("not an item: {:?}", mapped.entries);
    };
    let by_user = TurnOutcome::Interrupted {
        reason: InterruptReason::User,
    };
    assert_eq!(item.kind, ItemKind::TurnFinished { outcome: by_user });
}

/// Maps the events of one tool call and folds what comes out into its item. The state goes
/// through its JSON form between events, as it does through SQLite.
fn fold_tool_call(events: Vec<EventKind>) -> Item {
    let mut new_id = sequential_ids();
    let mut state = MappingState::new(0);
    let mut items = Items::new();
    let mut seq = 0;
    for event in events {
        let mapped = map_event(state, &Event::new(event), &mut new_id);
        state = serde_json::from_value(json!(mapped.state)).unwrap();
        for entry in mapped.entries {
            seq += 1;
            let entry = Entry {
                seq,
                timestamp: Timestamp::from_unix_millis(0).unwrap(),
                turn_id: entry.turn_id,
                body: entry.body,
            };
            items = fold(items, &entry);
        }
    }
    assert_eq!(items.len(), 1);
    items.into_iter().next().unwrap()
}

/// The patches that the end of a running call maps to.
fn patches_of_finished_call(
    status: ToolCallStatus,
    result: Value,
    images: &[ToolAttachment],
) -> Vec<Patch> {
    let call_id = ToolCallId::new("call-1");
    let mut new_id = sequential_ids();
    let started = EventKind::ToolCallStarted {
        call_id: call_id.clone(),
        tool_name: "screenshot".to_owned(),
        tool_kind: ToolKind::Other,
        input: json!({}),
        title: "screenshot".to_owned(),
    };
    let state = map_event(MappingState::new(0), &Event::new(started), &mut new_id).state;
    let finished = Event::new(EventKind::ToolCallFinished {
        call_id,
        status,
        result: Some(result),
        images: Vec::new(),
    });
    let mapped = map_event_with_images(state, &finished, images, &mut new_id);
    let patches = mapped.entries.into_iter().map(|entry| match entry.body {
        EntryBody::Patch { patch, .. } => patch,
        other => panic!("not a patch: {other:?}"),
    });
    patches.collect()
}

#[test]
fn a_tools_images_are_added_before_the_call_is_over_and_are_no_output() {
    let images = [
        ToolAttachment::Content(StoredAttachment {
            content_ref: ContentRef::new("blob-1"),
            name: "image.png".to_owned(),
            media_type: "image/png".to_owned(),
            size: 4,
            dimensions: None,
        }),
        ToolAttachment::LeftOut {
            media_type: "image/png".to_owned(),
            size: 11_534_336,
        },
    ];
    // The blocks that are left of them say nothing to the user.
    let result = json!([{ "type": "image" }, { "type": "image" }]);
    assert_eq!(
        patches_of_finished_call(ToolCallStatus::Completed, result, &images),
        [
            Patch::AddAttachments {
                attachments: images.to_vec()
            },
            Patch::SetStatus {
                status: ItemStatus::Completed
            },
        ]
    );
}

/// Some adapters don't take images out of a result yet.
#[test]
fn an_image_left_in_a_result_never_reaches_the_log() {
    let result = json!([
        { "type": "content", "content": {
            "type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo=",
        } },
        { "inlineData": { "mimeType": "image/jpeg", "data": "iVBORw0KGgo=" } },
        { "type": "resource", "resource": { "mimeType": "image/png", "blob": "iVBORw0KGgo=" } },
        { "type": "image", "file": { "type": "image/png", "base64": "iVBORw0KGgo=" } },
        { "type": "diff", "data": "kept" },
    ]);
    let patches = patches_of_finished_call(ToolCallStatus::Failed, result, &[]);
    let Patch::AppendOutput { output } = &patches[0] else {
        panic!("no output: {patches:?}");
    };
    assert_eq!(
        serde_json::from_str::<Value>(output).unwrap(),
        json!([
            { "type": "content", "content": { "type": "image", "mimeType": "image/png" } },
            { "inlineData": { "mimeType": "image/jpeg" } },
            { "type": "resource", "resource": { "mimeType": "image/png" } },
            { "type": "image", "file": { "type": "image/png" } },
            { "type": "diff", "data": "kept" },
        ])
    );
}

#[test]
fn a_tool_call_too_long_to_send_is_cut_short_where_it_is_too_long() {
    let call_id = ToolCallId::new("call-1");
    let started = |input: Value| EventKind::ToolCallStarted {
        call_id: call_id.clone(),
        tool_name: "Bash".to_owned(),
        tool_kind: ToolKind::Command,
        input,
        title: "Bash".to_owned(),
    };
    let output = |delta: String| EventKind::ToolOutputDelta {
        call_id: call_id.clone(),
        delta,
    };
    let finished = |result: Option<Value>| EventKind::ToolCallFinished {
        call_id: call_id.clone(),
        status: ToolCallStatus::Completed,
        result,
        images: Vec::new(),
    };
    // Each is over the limit only once JSON has escaped it.
    let long = "\u{1b}".repeat(3 * 1024 * 1024);
    let piece = "\u{1b}".repeat(300 * 1024);
    let streamed = [
        vec![started(json!({}))],
        vec![output(piece); 10],
        vec![finished(None)],
    ]
    .concat();
    let result = vec![started(json!({})), finished(Some(json!(long)))];
    for (what, events) in [("streamed output", streamed), ("a result", result)] {
        let item = json!(fold_tool_call(events));
        let len = item.to_string().len();
        assert!(len < MAX_FRAME_LEN, "{what}: {len} bytes");
        assert!(len > MAX_FRAME_LEN - 8 * 1024, "{what}: {len} bytes");
        assert_eq!(item["status"], "completed", "{what}");
        let output = item["output"].as_str().unwrap();
        assert!(output.ends_with(CUT_MARKER), "{what} isn't marked as cut");
        assert_eq!(output.matches(CUT_MARKER).count(), 1, "{what}");
    }

    // An input that is too long leaves room for the output, whether or not cutting it is enough.
    let short_strings = vec!["x".repeat(900); 20_000];
    for (what, input, cut_field) in [
        (
            "a long string",
            json!({ "command": long }),
            "/input/command",
        ),
        (
            "many short ones",
            json!({ "files": short_strings }),
            "/input",
        ),
    ] {
        let events = vec![started(input), output("ok".to_owned()), finished(None)];
        let item = json!(fold_tool_call(events));
        assert!(item.to_string().len() < MAX_FRAME_LEN, "{what}");
        let cut = item.pointer(cut_field).unwrap().as_str().unwrap();
        assert!(
            cut.ends_with(CUT_MARKER.trim_start()),
            "{what} isn't marked as cut"
        );
        assert_eq!(item["output"], "ok", "{what}");
        assert_eq!(item["status"], "completed", "{what}");
    }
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
/// none is left open when its Turn finishes, unless a Subagent still running holds it, and
/// that no event goes unrecognized.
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
    // A Subagent in the background outlives its Turn, with what it has open.
    let mut running = BTreeSet::new();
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
                            status: ItemStatus::Completed | ItemStatus::Failed | ItemStatus::Stopped,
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
        match &event.kind {
            EventKind::SubagentStarted { subagent, .. } => {
                running.insert(subagent.clone());
            }
            EventKind::SubagentFinished { subagent, .. } => {
                running.remove(subagent);
            }
            EventKind::TurnStarted { .. } => in_turn = true,
            EventKind::TurnFinished { .. } => {
                in_turn = false;
                let left_behind = open.iter().all(|item_id| {
                    !running.is_empty() && items.get(item_id).unwrap().scope.is_some()
                });
                assert!(left_behind, "{context}: still open: {open:?}");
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

fn session_event(millis: Option<i64>, event: Event) -> SessionEvent {
    SessionEvent {
        timestamp: millis.map(HarnessTimestamp::from_unix_millis),
        event,
    }
}

fn fold_external(entries: &[stead_daemon::mapper::ExternalEntry]) -> Items {
    let mut items = Items::new();
    for (index, entry) in entries.iter().enumerate() {
        let folded = Entry {
            seq: (index + 1) as u64,
            timestamp: entry.timestamp,
            turn_id: entry.turn_id.clone(),
            body: entry.body.clone(),
        };
        items = fold(items, &folded);
    }
    items
}

#[test]
fn external_events_prepend_a_catch_up_divider_and_mark_items_external() {
    let fallback = Timestamp::from_unix_millis(9_000).unwrap();
    let events = vec![
        session_event(
            Some(1_000),
            Event::new(EventKind::TurnStarted {
                cause: TurnCause::Message,
            })
            .with_anchor(Anchor::claude_uuid("u-ext")),
        ),
        session_event(
            Some(1_000),
            Event::new(EventKind::UserMessage {
                command_id: None,
                content: vec![ContentBlock::text("Outside Stead")],
            })
            .with_anchor(Anchor::claude_uuid("u-ext")),
        ),
        session_event(
            Some(2_000),
            Event::new(EventKind::AssistantMessageStarted {
                message_id: MessageId::new("a-ext"),
            })
            .with_anchor(Anchor::claude_uuid("a-ext")),
        ),
        session_event(
            Some(2_000),
            Event::new(EventKind::AssistantTextDelta {
                message_id: MessageId::new("a-ext"),
                delta: "From CLI".to_owned(),
            })
            .with_anchor(Anchor::claude_uuid("a-ext")),
        ),
        session_event(
            Some(2_000),
            Event::new(EventKind::AssistantMessageFinished {
                message_id: MessageId::new("a-ext"),
            })
            .with_anchor(Anchor::claude_uuid("a-ext")),
        ),
        session_event(
            None,
            Event::new(EventKind::TurnFinished {
                outcome: HarnessOutcome::Completed,
            })
            .with_anchor(Anchor::claude_uuid("a-ext")),
        ),
    ];

    let mut new_id = sequential_ids();
    let mapped = map_external_events(
        MappingState::new(1),
        &events,
        &ToolImages::default(),
        fallback,
        &mut new_id,
    );
    assert_eq!(mapped.state.session_index(), 1);
    assert!(!mapped.state.is_working());
    assert_eq!(mapped.last_anchor, Some(Anchor::claude_uuid("a-ext")));
    assert_eq!(mapped.entries[0].timestamp, fallback);
    assert_eq!(
        mapped.entries[1].timestamp,
        Timestamp::from_unix_millis(1_000).unwrap()
    );
    assert_eq!(mapped.entries.last().unwrap().timestamp, fallback);

    let items = fold_external(&mapped.entries);
    let list = items.as_slice();
    assert_eq!(list.len(), 5);
    assert_eq!(list[0].kind, ItemKind::ExternalCatchUp);
    assert_eq!(list[0].origin, Origin::Live);
    assert_eq!(list[0].turn_id, None);
    assert_eq!(list[0].session_index, 1);
    for item in &list[1..] {
        assert_eq!(item.origin, Origin::External);
        assert_eq!(item.session_index, 1);
        assert!(item.turn_id.is_some());
        assert_eq!(item.turn_id, list[1].turn_id);
    }
    assert_eq!(
        list[2].kind,
        ItemKind::UserMessage {
            text: "Outside Stead".to_owned(),
            attachments: Vec::new(),
            withdrawn: false,
            sender: None,
        }
    );
    assert_eq!(list[2].anchor, Some(HarnessAnchor::new("u-ext")));
    assert_eq!(
        list[3].kind,
        ItemKind::AssistantMessage {
            text: "From CLI".to_owned(),
        }
    );
    assert_eq!(
        list[4].kind,
        ItemKind::TurnFinished {
            outcome: TurnOutcome::Completed,
        }
    );
}

#[test]
fn external_catch_up_handles_pi_edge_cases_open_turns_and_preserves_waiting_state() {
    let fallback = Timestamp::from_unix_millis(5_000).unwrap();
    let mut state = MappingState::new(0);
    let waiting_cmd = Command::prompt_text(CommandId::new("cmd-waiting"), "Later");
    state.user_message_accepted(waiting_cmd.id.clone(), ItemId::new("item-waiting"));
    state.user_interrupted();

    let events = vec![
        // Stray call result, usage and TurnFinished with no Turn open (e.g. pi after crash/rewind).
        session_event(
            Some(100),
            Event::new(EventKind::ToolCallFinished {
                call_id: ToolCallId::new("old-call"),
                status: ToolCallStatus::Failed,
                result: None,
                images: Vec::new(),
            })
            .with_anchor(Anchor::pi_entry_id("e-stray-res")),
        ),
        session_event(
            Some(100),
            Event::new(EventKind::TurnFinished {
                outcome: HarnessOutcome::Interrupted,
            }),
        ),
        // External session switch must never be followed.
        session_event(
            Some(150),
            Event::new(EventKind::SessionSwitched {
                from: NativeSessionId::new("s-1"),
                to: NativeSessionId::new("s-2"),
                cause: SwitchCause::Harness,
            }),
        ),
        // UserMessage with no TurnStarted (pi steering after crash) opens a Turn automatically.
        session_event(
            Some(200),
            Event::new(EventKind::UserMessage {
                command_id: None,
                content: vec![ContentBlock::text("Continue")],
            })
            .with_anchor(Anchor::pi_entry_id("e-u1")),
        ),
        // Unfinished tool call and open Turn at the end of the read.
        session_event(
            Some(300),
            Event::new(EventKind::ToolCallStarted {
                call_id: ToolCallId::new("c-open"),
                tool_name: "Bash".to_owned(),
                tool_kind: ToolKind::Command,
                input: json!({ "command": "ls" }),
                title: "ls".to_owned(),
            })
            .with_anchor(Anchor::pi_entry_id("e-a1")),
        ),
        // Scoped Subagent anchor must not overwrite the main session's last_anchor.
        session_event(
            Some(350),
            Event::new(EventKind::Notice {
                level: stead_harness::NoticeLevel::Info,
                text: "subagent note".to_owned(),
            })
            .with_scope(SubagentScope::new("sub-1"))
            .with_anchor(Anchor::pi_entry_id("e-sub")),
        ),
    ];

    let mut new_id = sequential_ids();
    let mapped = map_external_events(
        state,
        &events,
        &ToolImages::default(),
        fallback,
        &mut new_id,
    );
    assert_eq!(mapped.state.session_index(), 0);
    assert_eq!(mapped.last_anchor, Some(Anchor::pi_entry_id("e-a1")));
    // Pending accepted message and interrupt_requested are untouched.
    assert!(
        mapped
            .state
            .is_between_turns(std::slice::from_ref(&waiting_cmd))
    );
    assert!(mapped.state.is_working());

    let items = fold_external(&mapped.entries);
    let list = items.as_slice();
    assert_eq!(list[0].kind, ItemKind::ExternalCatchUp);
    assert_eq!(
        list[1].kind,
        ItemKind::TurnStarted {
            cause: LogTurnCause::Message,
        }
    );
    assert_eq!(
        list[2].kind,
        ItemKind::UserMessage {
            text: "Continue".to_owned(),
            attachments: Vec::new(),
            withdrawn: false,
            sender: None,
        }
    );
    assert!(matches!(
        list[3].kind,
        ItemKind::ToolCall {
            status: ItemStatus::Failed,
            ..
        }
    ));
    assert_eq!(
        list.last().unwrap().kind,
        ItemKind::TurnFinished {
            outcome: TurnOutcome::Failed,
        }
    );
    // Verify interrupt_requested was preserved for Stead's next Turn.
    let started = map_event(
        mapped.state,
        &Event::new(EventKind::TurnStarted {
            cause: TurnCause::Message,
        }),
        &mut new_id,
    )
    .state;
    let finished = map_event(
        started,
        &Event::new(EventKind::TurnFinished {
            outcome: HarnessOutcome::Interrupted,
        }),
        &mut new_id,
    );
    let EntryBody::Create { item } = &finished.entries[0].body else {
        panic!("expected TurnFinished");
    };
    assert_eq!(
        item.kind,
        ItemKind::TurnFinished {
            outcome: TurnOutcome::Interrupted {
                reason: InterruptReason::User,
            },
        }
    );
}

#[test]
fn external_events_that_produce_no_items_emit_no_catch_up_divider_but_advance_last_anchor() {
    let fallback = Timestamp::from_unix_millis(5_000).unwrap();
    let events = vec![
        session_event(
            Some(100),
            Event::new(EventKind::Unrecognized {
                wire_type: Some("custom".to_owned()),
                raw: json!({ "type": "custom" }),
            })
            .with_anchor(Anchor::pi_entry_id("e-unrec")),
        ),
        session_event(
            Some(200),
            Event::new(EventKind::TurnFinished {
                outcome: HarnessOutcome::Completed,
            })
            .with_anchor(Anchor::pi_entry_id("e-done")),
        ),
    ];

    let mut new_id = sequential_ids();
    let mapped = map_external_events(
        MappingState::new(0),
        &events,
        &ToolImages::default(),
        fallback,
        &mut new_id,
    );
    assert!(mapped.entries.is_empty());
    assert_eq!(mapped.state.unrecognized_count(), 1);
    assert_eq!(mapped.last_anchor, Some(Anchor::pi_entry_id("e-done")));
}

#[test]
fn overlapping_external_turn_started_closes_previous_turn_without_stamping_new_anchor() {
    let fallback = Timestamp::from_unix_millis(5_000).unwrap();
    let events = vec![
        session_event(
            Some(100),
            Event::new(EventKind::TurnStarted {
                cause: TurnCause::Message,
            })
            .with_anchor(Anchor::claude_uuid("u-1")),
        ),
        session_event(
            Some(200),
            Event::new(EventKind::TurnStarted {
                cause: TurnCause::Message,
            })
            .with_anchor(Anchor::claude_uuid("u-2")),
        ),
        session_event(
            Some(300),
            Event::new(EventKind::TurnFinished {
                outcome: HarnessOutcome::Completed,
            })
            .with_anchor(Anchor::claude_uuid("a-2")),
        ),
    ];

    let mut new_id = sequential_ids();
    let mapped = map_external_events(
        MappingState::new(0),
        &events,
        &ToolImages::default(),
        fallback,
        &mut new_id,
    );
    let items = fold_external(&mapped.entries);
    let list = items.as_slice();
    assert_eq!(list[0].kind, ItemKind::ExternalCatchUp);
    assert_eq!(
        list[1].kind,
        ItemKind::TurnStarted {
            cause: LogTurnCause::Message,
        }
    );
    assert_eq!(list[1].anchor, Some(HarnessAnchor::new("u-1")));
    assert_eq!(
        list[2].kind,
        ItemKind::TurnFinished {
            outcome: TurnOutcome::Failed,
        }
    );
    assert_eq!(
        list[2].anchor, None,
        "synthetic close of the previous Turn must not take the next Turn's anchor"
    );
    assert_eq!(
        list[3].kind,
        ItemKind::TurnStarted {
            cause: LogTurnCause::Message,
        }
    );
    assert_eq!(list[3].anchor, Some(HarnessAnchor::new("u-2")));
    assert_eq!(
        list[4].kind,
        ItemKind::TurnFinished {
            outcome: TurnOutcome::Completed,
        }
    );
}

fn completed() -> Event {
    Event::new(EventKind::TurnFinished {
        outcome: HarnessOutcome::Completed,
    })
}

fn turn_started() -> Event {
    Event::new(EventKind::TurnStarted {
        cause: TurnCause::Message,
    })
}

/// Whether any of `events` counts as the user's activity, and the state after them.
fn owner_activity(
    mut state: MappingState,
    events: &[Event],
    new_id: &mut impl FnMut() -> Ulid,
) -> (bool, MappingState) {
    let mut is_active = false;
    for event in events {
        let mapped = map_event(state, event, &mut *new_id);
        is_active |= mapped.updates.owner_activity;
        state = mapped.state;
    }
    (is_active, state)
}

#[test]
fn a_turn_for_a_message_from_stead_is_not_the_users_activity_but_a_steer_into_it_is() {
    // A Harness echoes a message before its Turn, or in it.
    for events in [
        [turn_started(), echo("s"), completed()],
        [echo("s"), turn_started(), completed()],
    ] {
        let mut new_id = sequential_ids();
        let mut state = MappingState::new(0);
        state.stead_message_accepted(CommandId::new("s"), ItemId::new("from-stead"));
        let (is_active, mut state) = owner_activity(state, &events[..2], &mut new_id);
        assert!(!is_active);
        state.user_message_accepted(CommandId::new("u"), ItemId::new("steer"));
        let (is_active, state) = owner_activity(state, &[echo("u")], &mut new_id);
        assert!(is_active);
        let (is_active, mut state) = owner_activity(state, &events[2..], &mut new_id);
        assert!(!is_active);

        state.user_message_accepted(CommandId::new("v"), ItemId::new("next"));
        let (is_active, _) = owner_activity(state, &[turn_started()], &mut new_id);
        assert!(is_active);
    }
}

#[test]
fn a_message_from_stead_that_is_lost_with_the_process_is_not_the_users_activity() {
    let mut state = MappingState::new(0);
    state.stead_message_accepted(CommandId::new("s"), ItemId::new("from-stead"));
    let kept = BTreeSet::new();
    let ended = process_ended(state, TurnOutcome::Failed, &kept, None, sequential_ids());
    assert!(!ended.updates.owner_activity);
    assert!(!ended.state.is_working());
}

#[test]
fn a_refused_message_keeps_its_item_and_goes_out_as_another_command() {
    let mut state = MappingState::new(0);
    state.user_message_accepted(CommandId::new("a"), ItemId::new("message"));
    let command = Command::prompt_text(CommandId::new("a"), "Hi");
    let refused = Event::new(EventKind::MessageRefused {
        command: command.clone(),
    });
    let mut new_id = sequential_ids();
    let mapped = map_event(state, &refused, &mut new_id);
    assert_eq!(mapped.entries, []);
    assert_eq!(mapped.state.thread_state(), ThreadState::Working);
    let [
        Resent {
            refused,
            command: again,
            item_id,
        },
    ] = &mapped.updates.resent[..]
    else {
        panic!("not sent again: {:?}", mapped.updates);
    };
    assert_eq!(*refused, command.id);
    assert_eq!(*item_id, Some(ItemId::new("message")));
    assert_ne!(again.id, command.id);
    assert_eq!(again.body, command.body);

    let echoed = map_event(mapped.state, &turn_started(), &mut new_id);
    let turn_id = echoed.state.current_turn_id().unwrap().clone();
    let echoed = map_event(echoed.state, &echo(again.id.as_str()), &mut new_id);
    let read = Patch::SetTurn { turn_id };
    assert_eq!(patches(&echoed.entries), [("message", &read)]);
}

#[test]
fn a_refused_message_that_the_user_takes_back_is_over() {
    let mut state = MappingState::new(0);
    state.user_message_accepted(CommandId::new("a"), ItemId::new("message"));
    state.withdraw(CommandId::new("a"));
    let command = Command::prompt_text(CommandId::new("a"), "Hi");
    let refused = Event::new(EventKind::MessageRefused { command });
    let mapped = map_event(state, &refused, sequential_ids());
    assert_eq!(patches(&mapped.entries), [("message", &Patch::Withdraw)]);
    assert_eq!(mapped.updates.resent, []);
    assert!(mapped.updates.withdrawal_settled);
    assert!(!mapped.state.is_working());
}

/// The next process would start a Turn for it. What is the user's is over, like all else that the
/// agent hasn't read then, but nobody can send a message from Stead again.
#[test]
fn a_message_refused_after_a_stop_is_not_sent_again_and_only_steads_waits_again() {
    for is_from_stead in [false, true] {
        let mut state = MappingState::new(0);
        let (id, item_id) = (CommandId::new("a"), ItemId::new("message"));
        if is_from_stead {
            state.stead_message_accepted(id.clone(), item_id.clone());
        } else {
            state.user_message_accepted(id.clone(), item_id.clone());
        }
        state.stop();
        let command = Command::prompt_text(id, "Hi");
        let refused = Event::new(EventKind::MessageRefused { command });
        let mapped = map_event(state, &refused, sequential_ids());
        assert_eq!(patches(&mapped.entries), [("message", &Patch::Withdraw)]);
        assert_eq!(mapped.updates.resent, []);
        let requeued = if is_from_stead { vec![item_id] } else { vec![] };
        assert_eq!(mapped.updates.requeued, requeued);
        assert!(!mapped.state.is_working());
    }
}

/// Steady can lose track of a message that the Harness session has, such as in a crash.
#[test]
fn a_message_from_stead_that_is_only_in_the_harness_session_is_still_not_the_users() {
    let message = |text: &str| {
        let kind = EventKind::UserMessage {
            command_id: None,
            content: vec![ContentBlock::text(text)],
        };
        session_event(None, Event::new(kind))
    };
    let events = [
        message("[Stead] This is an automatic message, not from the user.\n\nGo on."),
        message("Is this [Stead] of yours any good?"),
    ];
    let now = Timestamp::from_unix_millis(0).unwrap();
    let mapped = map_external_events(
        MappingState::new(0),
        &events,
        &ToolImages::default(),
        now,
        sequential_ids(),
    );
    let senders: Vec<Option<MessageSender>> = fold_external(&mapped.entries)
        .into_iter()
        .filter_map(|item| match item.kind {
            ItemKind::UserMessage { sender, .. } => Some(sender),
            _ => None,
        })
        .collect();
    let reasons = Vec::new();
    assert_eq!(senders, [Some(MessageSender::Stead { reasons }), None]);
}

#[test]
fn turn_usage_and_rate_limits_produce_state_updates_and_no_log_entries() {
    let mut new_id = sequential_ids();
    let (state, _) = step_with(MappingState::new(0), turn_started(), &mut new_id);
    let turn_id = state.current_turn_id().unwrap().clone();

    let usage_event = Event::new(EventKind::TurnUsage {
        input_tokens: 100,
        cache_read_tokens: 50,
        cache_write_tokens: 25,
        output_tokens: 40,
        model: "claude-opus-4-7".to_owned(),
        cost: Some(stead_harness::Cost {
            nanos: 12_500_000,
            currency: "USD".to_owned(),
        }),
        speed: Some("fast".to_owned()),
    });
    let mapped = map_event(state, &usage_event, &mut new_id);
    assert!(mapped.entries.is_empty());
    let usage = mapped.updates.turn_usage.expect("turn_usage update");
    assert_eq!(usage.turn_id, Some(turn_id));
    assert_eq!(usage.model, "claude-opus-4-7");
    assert_eq!(usage.speed.as_deref(), Some("fast"));
    assert_eq!(usage.input_tokens, 100);
    assert_eq!(usage.cache_read_tokens, 50);
    assert_eq!(usage.cache_write_tokens, 25);
    assert_eq!(usage.output_tokens, 40);
    assert_eq!(usage.cost.as_ref().map(|c| c.nanos), Some(12_500_000));

    let window = stead_harness::launch::UsageWindow {
        name: "five_hour".to_owned(),
        used_percent: 65,
        resets_at: Some(stead_harness::Timestamp::from_unix_millis(
            1_800_000_000_000,
        )),
    };
    let rate_event = Event::new(EventKind::RateLimits {
        windows: vec![window.clone()],
    });
    let mapped = map_event(mapped.state, &rate_event, &mut new_id);
    assert!(mapped.entries.is_empty());
    assert_eq!(mapped.updates.rate_limits, Some(vec![window]));
}

#[test]
fn scheduled_resume_probe_stays_silent_on_refusal_and_commits_on_real_work() {
    use stead_daemon::mapper::{MappedEntry, ScheduledResumeEvent};

    let make_probe_state = || {
        let mut new_id = sequential_ids();
        let (state, _) = step_with(MappingState::new(0), turn_started(), &mut new_id);
        let (state, _) = step_with(
            state,
            Event::new(EventKind::UsageLimit {
                limit: Some("five_hour".to_owned()),
                resets_at: Some(stead_harness::Timestamp::from_unix_millis(
                    1_700_000_060_000,
                )),
            }),
            &mut new_id,
        );
        let (mut state, _) = step_with(
            state,
            Event::new(EventKind::TurnFinished {
                outcome: stead_harness::TurnOutcome::Completed,
            }),
            &mut new_id,
        );
        assert_eq!(
            state.thread_state(),
            stead_protocol::thread::ThreadState::WaitingForReset
        );
        let user_entry = MappedEntry {
            turn_id: None,
            body: EntryBody::Create {
                item: Item {
                    id: ItemId::new("resume-item"),
                    turn_id: None,
                    scope: None,
                    session_index: 0,
                    anchor: None,
                    origin: Origin::Live,
                    rewound_by: None,
                    resolution: None,
                    kind: ItemKind::UserMessage {
                        text: "Resume".to_owned(),
                        attachments: Vec::new(),
                        withdrawn: false,
                        sender: None,
                    },
                },
            },
        };
        state.begin_scheduled_resume(
            CommandId::new("cmd-probe"),
            ItemId::new("resume-item"),
            user_entry,
        );
        (state, new_id)
    };

    // Case 1: Refusal by usage limit produces ZERO log entries and emits UsageLimited.
    let (state, mut new_id) = make_probe_state();
    let m1 = map_event(state, &turn_started(), &mut new_id);
    assert!(m1.entries.is_empty());
    assert_eq!(
        m1.state.thread_state(),
        stead_protocol::thread::ThreadState::WaitingForReset
    );
    let m2 = map_event(
        m1.state,
        &Event::new(EventKind::UsageLimit {
            limit: Some("five_hour".to_owned()),
            resets_at: None,
        }),
        &mut new_id,
    );
    assert!(m2.entries.is_empty());
    let m3 = map_event(
        m2.state,
        &Event::new(EventKind::TurnFinished {
            outcome: stead_harness::TurnOutcome::Failed {
                error: "limit".to_owned(),
            },
        }),
        &mut new_id,
    );
    assert!(m3.entries.is_empty());
    assert_eq!(
        m3.updates.scheduled_resume,
        Some(ScheduledResumeEvent::UsageLimited {
            limit: Some("five_hour".to_owned()),
            resets_at: None,
        })
    );
    assert_eq!(
        m3.state.thread_state(),
        stead_protocol::thread::ThreadState::WaitingForReset
    );

    // Case 2: Real work flushes buffered user_message + turn_started and emits Resumed.
    let (state, mut new_id) = make_probe_state();
    let m1 = map_event(state, &turn_started(), &mut new_id);
    assert!(m1.entries.is_empty());
    let m2 = map_event(
        m1.state,
        &Event::new(EventKind::AssistantMessageStarted {
            message_id: MessageId::new("m1"),
        }),
        &mut new_id,
    );
    assert_eq!(
        m2.updates.scheduled_resume,
        Some(ScheduledResumeEvent::Resumed)
    );
    assert!(
        m2.entries.len() >= 3,
        "buffered user_message + turn_started + assistant_message"
    );
    assert_eq!(
        m2.state.thread_state(),
        stead_protocol::thread::ThreadState::Working
    );

    // Case 3: Cancelled refused probe absorbs pending TurnFinished silently and never orphans
    // a subsequent Resume now command, even if the new command echoes before TurnFinished.
    let (state, mut new_id) = make_probe_state();
    let m1 = map_event(state, &turn_started(), &mut new_id);
    let mut m2 = map_event(
        m1.state,
        &Event::new(EventKind::UsageLimit {
            limit: Some("five_hour".to_owned()),
            resets_at: None,
        }),
        &mut new_id,
    );
    // Simulate `resume_now` arriving after UsageLimit but before TurnFinished:
    m2.state.cancel_scheduled_resume();
    m2.state.stead_message_accepted(
        CommandId::new("cmd-resume-now"),
        ItemId::new("item-resume-now"),
    );
    // Refused probe's TurnFinished arrives -> absorbed silently with ZERO log entries!
    let m3 = map_event(
        m2.state,
        &Event::new(EventKind::TurnFinished {
            outcome: stead_harness::TurnOutcome::Failed {
                error: "limit".to_owned(),
            },
        }),
        &mut new_id,
    );
    assert!(
        m3.entries.is_empty(),
        "refused cancelled probe must not emit orphan TurnFinished"
    );
    assert!(!m3.state.has_scheduled_resume());
    assert!(m3.state.is_working(), "resume_now command remains accepted");

    // And if Interrupt drops a cancelled probe without TurnFinished and a new accepted command
    // echoes, the new command clears the cancelled probe instead of being swallowed.
    let (mut state, mut new_id) = make_probe_state();
    state.cancel_scheduled_resume();
    state.user_message_accepted(CommandId::new("cmd-next"), ItemId::new("item-next"));
    let echoed = map_event(
        state,
        &Event::new(EventKind::UserMessage {
            command_id: Some(CommandId::new("cmd-next")),
            content: vec![ContentBlock::text("Hello")],
        }),
        &mut new_id,
    );
    assert!(!echoed.state.has_scheduled_resume());
    assert!(echoed.updates.owner_activity);

    // Case 4 (Finding 1A): SteerWithdrawalFinished(Withdrawn) for a cancelled probe clears
    // `scheduled_resume` so `is_between_turns` is true and the Thread never wedges.
    let (mut state, mut new_id) = make_probe_state();
    state.cancel_scheduled_resume();
    state.clear_usage_limit();
    let withdrawn = map_event(
        state,
        &Event::new(EventKind::SteerWithdrawalFinished {
            steer: CommandId::new("cmd-probe"),
            outcome: WithdrawalOutcome::Withdrawn,
        }),
        &mut new_id,
    );
    assert!(!withdrawn.state.has_scheduled_resume());
    assert!(withdrawn.state.is_between_turns(&[]));
    assert_eq!(
        withdrawn.state.thread_state(),
        stead_protocol::thread::ThreadState::Idle
    );

    // Case 5 (Finding 1B): When TurnStarted precedes UserMessage for an accepted command after a
    // cancelled probe, TurnStarted is emitted with the live turn_id, SetTurn binds the item, and
    // TurnFinished returns the Thread to Idle instead of wedging in Working.
    let (mut state, mut new_id) = make_probe_state();
    state.cancel_scheduled_resume();
    state.user_message_accepted(CommandId::new("cmd-next"), ItemId::new("item-next"));
    let started = map_event(state, &turn_started(), &mut new_id);
    let live_turn_id = started
        .state
        .current_turn_id()
        .expect("turn_id opened")
        .clone();
    let echoed = map_event(
        started.state,
        &Event::new(EventKind::UserMessage {
            command_id: Some(CommandId::new("cmd-next")),
            content: vec![ContentBlock::text("Hello")],
        }),
        &mut new_id,
    );
    assert!(!echoed.state.has_scheduled_resume());
    assert_eq!(echoed.state.current_turn_id(), Some(&live_turn_id));
    assert!(echoed.entries.iter().any(|e| matches!(
        &e.body,
        EntryBody::Create { item } if matches!(item.kind, ItemKind::TurnStarted { .. })
    )));
    assert!(echoed.entries.iter().any(|e| matches!(
        &e.body,
        EntryBody::Patch { item_id, patch: Patch::SetTurn { turn_id } }
            if item_id.as_str() == "item-next" && *turn_id == live_turn_id
    )));
    let finished = map_event(
        echoed.state,
        &Event::new(EventKind::TurnFinished {
            outcome: stead_harness::TurnOutcome::Completed,
        }),
        &mut new_id,
    );
    assert_eq!(
        finished.state.thread_state(),
        stead_protocol::thread::ThreadState::Idle
    );
    assert!(finished.state.is_between_turns(&[]));

    // Case 6 (Finding 2): Stale UsageLimit + TurnFinished for a cancelled probe does NOT re-set
    // `usage_limited` or trap the next session in WaitingForReset, while still reporting quota.
    let (mut state, mut new_id) = make_probe_state();
    state.cancel_scheduled_resume();
    state.clear_usage_limit();
    let stale_limit = map_event(
        state,
        &Event::new(EventKind::UsageLimit {
            limit: Some("five_hour".to_owned()),
            resets_at: None,
        }),
        &mut new_id,
    );
    assert!(!stale_limit.state.is_usage_limited());
    assert!(stale_limit.updates.usage_limit.is_some());
    let finished = map_event(
        stale_limit.state,
        &Event::new(EventKind::TurnFinished {
            outcome: stead_harness::TurnOutcome::Failed {
                error: "limit".to_owned(),
            },
        }),
        &mut new_id,
    );
    assert!(!finished.state.is_usage_limited());
    assert_eq!(
        finished.state.thread_state(),
        stead_protocol::thread::ThreadState::Idle
    );
    assert!(!finished.state.into_next_session().is_usage_limited());

    // Case 7 (Finding 5): Background Subagent events during a tentative scheduled-resume probe
    // write straight to the log (turn_id: None), never prematurely commit ResumedAtReset, and
    // survive when the main probe is refused.
    let (state, mut new_id) = make_probe_state();
    let sub = SubagentScope::new("bg-sub-1");
    let m0 = map_event(state, &turn_started(), &mut new_id);
    // Simulate a background Subagent already tracked on the session before the probe started
    // (and scoped work + approval arriving during the tentative probe).
    let mut state = m0.state;
    let mut sub_start = Event::new(EventKind::SubagentStarted {
        subagent: sub.clone(),
        call_id: None,
        description: "bg worker".to_owned(),
        agent_type: None,
        prompt: None,
    });
    sub_start.scope = Some(SubagentScope::new("parent-bg"));
    let m1 = map_event(state, &sub_start, &mut new_id);
    assert!(
        m1.updates.scheduled_resume.is_none(),
        "scoped SubagentStarted must not commit main probe"
    );
    assert!(
        m1.state.has_scheduled_resume(),
        "main probe stays tentative"
    );
    assert!(
        !m1.entries.is_empty() && m1.entries.iter().all(|e| e.turn_id.is_none()),
        "scoped Subagent entries write directly with turn_id: None"
    );
    state = m1.state;

    let mut sub_msg = Event::new(EventKind::AssistantMessageStarted {
        message_id: MessageId::new("bg-msg"),
    });
    sub_msg.scope = Some(sub.clone());
    let m2 = map_event(state, &sub_msg, &mut new_id);
    assert!(m2.updates.scheduled_resume.is_none());
    assert!(m2.state.has_scheduled_resume());
    assert!(!m2.entries.is_empty());

    let mut sub_approval = Event::new(EventKind::ApprovalRequested {
        request_id: stead_harness::request::RequestId::new("bg-req"),
        call_id: None,
        title: "Run check".to_owned(),
        reason: None,
        input: serde_json::json!({}),
        options: vec![],
    });
    sub_approval.scope = Some(sub.clone());
    let m3 = map_event(m2.state, &sub_approval, &mut new_id);
    assert!(m3.updates.scheduled_resume.is_none());
    assert!(m3.state.has_scheduled_resume());
    assert!(m3.state.has_blocking_request());

    // Now the main probe is refused: Subagent's open approval and SubagentFinished survive!
    let m4 = map_event(
        m3.state,
        &Event::new(EventKind::UsageLimit {
            limit: Some("five_hour".to_owned()),
            resets_at: None,
        }),
        &mut new_id,
    );
    let m5 = map_event(
        m4.state,
        &Event::new(EventKind::SubagentFinished {
            subagent: sub,
            outcome: stead_harness::SubagentOutcome::Completed,
            result: Some("subagent result".to_owned()),
        }),
        &mut new_id,
    );
    assert!(
        !m5.entries.is_empty(),
        "SubagentFinished must write directly even while main probe is refused"
    );
    let m6 = map_event(
        m5.state,
        &Event::new(EventKind::TurnFinished {
            outcome: stead_harness::TurnOutcome::Failed {
                error: "limit".to_owned(),
            },
        }),
        &mut new_id,
    );
    assert!(
        m6.state.has_blocking_request(),
        "refusing the main probe must not wipe background Subagent open requests"
    );

    // Case 8 (R2-1 & R2-4): Dropping a probe pushes its command_id onto `updates.withdrawn` across
    // SteerWithdrawalFinished (settling refused probes instead of dropping retries), MessageRefused,
    // TurnFinished, and cancelled-probe UserMessage recovery (with `anchor: None` on synthesized
    // TurnStarted).
    {
        // 8a: SteerWithdrawalFinished(Withdrawn) on a refused (uncancelled) probe settles retries
        // AND reports command_id in `updates.withdrawn`.
        let (state, mut new_id) = make_probe_state();
        let m1 = map_event(state, &turn_started(), &mut new_id);
        let m2 = map_event(
            m1.state,
            &Event::new(EventKind::UsageLimit {
                limit: Some("five_hour".to_owned()),
                resets_at: None,
            }),
            &mut new_id,
        );
        let withdrawn = map_event(
            m2.state,
            &Event::new(EventKind::SteerWithdrawalFinished {
                steer: CommandId::new("cmd-probe"),
                outcome: WithdrawalOutcome::Withdrawn,
            }),
            &mut new_id,
        );
        assert_eq!(withdrawn.updates.withdrawn, [CommandId::new("cmd-probe")]);
        assert_eq!(
            withdrawn.updates.scheduled_resume,
            Some(ScheduledResumeEvent::UsageLimited {
                limit: Some("five_hour".to_owned()),
                resets_at: None,
            })
        );
        assert!(!withdrawn.state.has_scheduled_resume());

        // 8b: MessageRefused for a cancelled probe reports `updates.withdrawn`.
        let (mut state, mut new_id) = make_probe_state();
        state.cancel_scheduled_resume();
        let refused = map_event(
            state,
            &Event::new(EventKind::MessageRefused {
                command: Command::prompt_text(CommandId::new("cmd-probe"), "Resume"),
            }),
            &mut new_id,
        );
        assert_eq!(refused.updates.withdrawn, [CommandId::new("cmd-probe")]);
        assert!(!refused.state.has_scheduled_resume());

        // 8c: TurnFinished for a cancelled or refused probe reports `updates.withdrawn`.
        let (state, mut new_id) = make_probe_state();
        let m1 = map_event(state, &turn_started(), &mut new_id);
        let m2 = map_event(
            m1.state,
            &Event::new(EventKind::UsageLimit {
                limit: Some("five_hour".to_owned()),
                resets_at: None,
            }),
            &mut new_id,
        );
        let m3 = map_event(
            m2.state,
            &Event::new(EventKind::TurnFinished {
                outcome: stead_harness::TurnOutcome::Failed {
                    error: "limit".to_owned(),
                },
            }),
            &mut new_id,
        );
        assert_eq!(m3.updates.withdrawn, [CommandId::new("cmd-probe")]);

        // 8d: Cancelled-probe UserMessage recovery reports `updates.withdrawn` and stamps the
        // user message's anchor ONLY onto the UserMessage, leaving synthesized TurnStarted with
        // `anchor: None` (R2-4).
        let (mut state, mut new_id) = make_probe_state();
        state.cancel_scheduled_resume();
        state.user_message_accepted(CommandId::new("cmd-next"), ItemId::new("item-next"));
        let started = map_event(state, &turn_started(), &mut new_id);
        let mut msg_event = Event::new(EventKind::UserMessage {
            command_id: Some(CommandId::new("cmd-next")),
            content: vec![ContentBlock::text("Hello")],
        });
        msg_event.anchor = Some(Anchor::claude_uuid("u-anchor-1"));
        let echoed = map_event(started.state, &msg_event, &mut new_id);
        assert_eq!(echoed.updates.withdrawn, [CommandId::new("cmd-probe")]);
        let turn_start_entry = echoed
            .entries
            .iter()
            .find_map(|e| match &e.body {
                EntryBody::Create { item } if matches!(item.kind, ItemKind::TurnStarted { .. }) => {
                    Some(item)
                }
                _ => None,
            })
            .expect("synthesized TurnStarted");
        assert_eq!(
            turn_start_entry.anchor, None,
            "synthesized TurnStarted must not copy the UserMessage's anchor"
        );
        assert!(echoed.entries.iter().any(|e| matches!(
            &e.body,
            EntryBody::Patch {
                item_id,
                patch: Patch::SetAnchor { anchor }
            } if item_id.as_str() == "item-next" && anchor.as_str() == "u-anchor-1"
        )));
    }

    // Case 9 (Subagent Member 1): `close_open_items` during `process_ended` with a kept un-echoed
    // probe writes Patch::SetStatus directly to `entries` instead of buffering into `probe.buffered`.
    {
        let (state, mut new_id) = make_probe_state();
        let bg = SubagentScope::new("bg-p0");
        let mut start_bg = Event::new(EventKind::SubagentStarted {
            subagent: bg.clone(),
            call_id: None,
            description: "P0 bg worker".to_owned(),
            agent_type: None,
            prompt: None,
        });
        start_bg.scope = Some(SubagentScope::new("bg-root"));
        let m1 = map_event(state, &start_bg, &mut new_id);
        let mut bg_msg = Event::new(EventKind::AssistantMessageStarted {
            message_id: MessageId::new("p0-msg"),
        });
        bg_msg.scope = Some(bg.clone());
        let m2 = map_event(m1.state, &bg_msg, &mut new_id);
        let mut bg_tool = Event::new(EventKind::ToolCallStarted {
            call_id: ToolCallId::new("p0-tool"),
            tool_name: "Bash".to_owned(),
            tool_kind: ToolKind::Command,
            input: serde_json::json!({}),
            title: String::new(),
        });
        bg_tool.scope = Some(bg);
        let m3 = map_event(m2.state, &bg_tool, &mut new_id);

        let kept = BTreeSet::from([CommandId::new("cmd-probe")]);
        let ended = process_ended(m3.state, TurnOutcome::Failed, &kept, None, &mut new_id);
        assert!(
            ended.state.has_scheduled_resume(),
            "un-echoed probe is kept"
        );
        let status_patches = ended
            .entries
            .iter()
            .filter(|e| {
                matches!(
                    &e.body,
                    EntryBody::Patch {
                        patch: Patch::SetStatus { .. },
                        ..
                    }
                )
            })
            .count();
        assert_eq!(
            status_patches, 3,
            "all 3 open P0 items (msg, tool, subagent) must emit SetStatus directly: {:?}",
            ended.entries
        );
        assert!(ended.entries.iter().all(|e| e.turn_id.is_none()));
    }

    // Case 10 (Subagent Member 2): Scoped `UsageLimit` from a background Subagent records quota
    // without poisoning `probe.refused`, clearing `probe.buffered`, or setting `usage_limited`.
    {
        let (state, mut new_id) = make_probe_state();
        let m1 = map_event(state, &turn_started(), &mut new_id);
        let mut scoped_limit = Event::new(EventKind::UsageLimit {
            limit: Some("subagent_model".to_owned()),
            resets_at: None,
        });
        scoped_limit.scope = Some(SubagentScope::new("bg-sub"));
        let m2 = map_event(m1.state, &scoped_limit, &mut new_id);
        assert!(
            m2.updates.usage_limit.is_some(),
            "quota reading still surfaces"
        );
        assert!(
            !m2.state.is_scheduled_resume_suppressed(),
            "scoped UsageLimit must not poison main probe"
        );
        let m3 = map_event(
            m2.state,
            &Event::new(EventKind::AssistantMessageStarted {
                message_id: MessageId::new("main-ok"),
            }),
            &mut new_id,
        );
        assert_eq!(
            m3.updates.scheduled_resume,
            Some(ScheduledResumeEvent::Resumed)
        );
        assert!(m3.entries.len() >= 3);

        // Outside a probe, scoped UsageLimit also never sets `usage_limited`.
        let idle = MappingState::new(0);
        let m_idle = map_event(idle, &scoped_limit, &mut new_id);
        assert!(!m_idle.state.is_usage_limited());
        assert!(m_idle.updates.usage_limit.is_some());
    }

    // Case 11 (Subagent Member 3): Uncommitted probe `turn_id` never leaks onto `visible_turn_id`,
    // `mapper::notice`, or nested Subagent `TrackedSubagent.turn_id` / `replace_subagent_item`.
    {
        let (state, mut new_id) = make_probe_state();
        let m1 = map_event(state, &turn_started(), &mut new_id);
        assert!(m1.state.current_turn_id().is_some());
        assert_eq!(m1.state.visible_turn_id(), None);
        let notice = stead_daemon::mapper::notice(
            &m1.state,
            stead_protocol::thread_log::NoticeLevel::Warning,
            "option dropped".to_owned(),
            new_id(),
        );
        assert_eq!(notice.turn_id, None);

        let nested = SubagentScope::new("nested-bg");
        let mut start_nested = Event::new(EventKind::SubagentStarted {
            subagent: nested.clone(),
            call_id: None,
            description: "Nested".to_owned(),
            agent_type: None,
            prompt: None,
        });
        start_nested.scope = Some(SubagentScope::new("parent-bg"));
        let m2 = map_event(m1.state, &start_nested, &mut new_id);
        assert!(m2.entries.iter().all(|e| e.turn_id.is_none()));

        let mut model_changed = Event::new(EventKind::ModelChanged {
            model: "claude-haiku".to_owned(),
            effort: None,
        });
        model_changed.scope = Some(nested);
        let m3 = map_event(m2.state, &model_changed, &mut new_id);
        assert!(!m3.entries.is_empty());
        assert!(
            m3.entries.iter().all(|e| e.turn_id.is_none()),
            "replace_subagent_item must not stamp phantom probe turn_id: {:?}",
            m3.entries
        );
    }

    // Case 12 (Subagent Member 4): `TurnStarted { cause: BackgroundWork }` while probe is armed
    // runs visibly without hijacking or committing the probe, and `has_background_work()` stays
    // true for running background Subagents while a silent probe holds `turn_id`.
    {
        let (state, mut new_id) = make_probe_state();
        // Start a background Subagent before the probe starts its Turn.
        let bg = SubagentScope::new("bg-worker");
        let mut bg_start = Event::new(EventKind::SubagentStarted {
            subagent: bg.clone(),
            call_id: None,
            description: "Bg".to_owned(),
            agent_type: None,
            prompt: None,
        });
        bg_start.scope = Some(SubagentScope::new("bg-parent"));
        let m0 = map_event(state, &bg_start, &mut new_id);

        // Claude emits BackgroundWork Turn while `cmd-probe` is still armed in outbox.
        let bg_turn_start = Event::new(EventKind::TurnStarted {
            cause: stead_harness::TurnCause::BackgroundWork { finished: vec![] },
        });
        let m1 = map_event(m0.state, &bg_turn_start, &mut new_id);
        assert!(
            !m1.entries.is_empty(),
            "BackgroundWork TurnStarted must write directly"
        );
        assert!(m1.state.visible_turn_id().is_some());
        assert_eq!(
            m1.state.thread_state(),
            stead_protocol::thread::ThreadState::Working
        );
        let m2 = map_event(
            m1.state,
            &Event::new(EventKind::AssistantMessageStarted {
                message_id: MessageId::new("bg-reply"),
            }),
            &mut new_id,
        );
        assert!(
            m2.updates.scheduled_resume.is_none(),
            "BackgroundWork turn must not falsely commit unsent probe"
        );
        assert!(m2.state.has_scheduled_resume());
        let m3 = map_event(
            m2.state,
            &Event::new(EventKind::TurnFinished {
                outcome: stead_harness::TurnOutcome::Completed,
            }),
            &mut new_id,
        );
        assert!(
            m3.entries
                .iter()
                .any(|e| matches!(e.turn_outcome(), Some(TurnOutcome::Completed)))
        );
        assert!(m3.state.has_scheduled_resume());
        assert_eq!(
            m3.state.thread_state(),
            stead_protocol::thread::ThreadState::WaitingForReset
        );

        // Now the real probe Turn starts: `has_background_work()` must STILL report true while
        // the silent probe holds `turn_id` and `bg-worker` is running!
        let m4 = map_event(m3.state, &turn_started(), &mut new_id);
        assert!(m4.entries.is_empty(), "probe TurnStarted is buffered");
        assert!(
            m4.state.has_background_work(),
            "running background Subagent must remain visible to thread_stop during silent probe"
        );
        assert_eq!(m4.state.visible_turn_id(), None);

        // Also verify a cancelled probe armed in outbox does not swallow a BackgroundWork Turn.
        let (mut state, mut new_id) = make_probe_state();
        state.cancel_scheduled_resume();
        state.clear_usage_limit();
        let c1 = map_event(state, &bg_turn_start, &mut new_id);
        assert!(!c1.entries.is_empty());
        let c2 = map_event(
            c1.state,
            &Event::new(EventKind::AssistantMessageStarted {
                message_id: MessageId::new("bg-after-cancel"),
            }),
            &mut new_id,
        );
        assert!(!c2.entries.is_empty());
        let c3 = map_event(
            c2.state,
            &Event::new(EventKind::TurnFinished {
                outcome: stead_harness::TurnOutcome::Completed,
            }),
            &mut new_id,
        );
        assert!(
            c3.entries
                .iter()
                .any(|e| matches!(e.turn_outcome(), Some(TurnOutcome::Completed)))
        );
        assert_eq!(
            c3.state.thread_state(),
            stead_protocol::thread::ThreadState::Idle
        );
    }
}

#[test]
fn pre_turn_probe_echo_stays_invisible_and_preserves_background_work_and_retries() {
    use stead_daemon::mapper::{MappedEntry, ScheduledResumeEvent};

    let make_probe_state = || {
        let mut new_id = sequential_ids();
        let mut state = MappingState::new(0);
        let user_entry = MappedEntry {
            turn_id: None,
            body: EntryBody::Create {
                item: Item {
                    id: ItemId::new("item-probe"),
                    turn_id: None,
                    scope: None,
                    session_index: 0,
                    anchor: None,
                    origin: Origin::Live,
                    rewound_by: None,
                    resolution: None,
                    kind: ItemKind::UserMessage {
                        text: "Resume".to_owned(),
                        attachments: Vec::new(),
                        withdrawn: false,
                        sender: None,
                    },
                },
            },
        };
        state.begin_scheduled_resume(
            CommandId::new("cmd-probe"),
            ItemId::new("item-probe"),
            user_entry,
        );
        let _ = new_id();
        (state, new_id)
    };
    let echo_probe = |anchor: Option<&str>| {
        let mut event = Event::new(EventKind::UserMessage {
            command_id: Some(CommandId::new("cmd-probe")),
            content: vec![ContentBlock::text("Resume")],
        });
        event.anchor = anchor.map(Anchor::acp_message_id);
        event
    };
    let bg_turn_start = Event::new(EventKind::TurnStarted {
        cause: TurnCause::BackgroundWork { finished: vec![] },
    });
    let turn_started = Event::new(EventKind::TurnStarted {
        cause: TurnCause::Message,
    });
    let turn_completed = Event::new(EventKind::TurnFinished {
        outcome: HarnessOutcome::Completed,
    });

    // 1. Pre-TurnStarted UserMessage(cmd-probe) (ACP v2 PromptAnswer::Accepted) keeps the probe
    //    completely invisible, buffers SetAnchor, reports !is_between_turns, and flushes UserMessage
    //    + SetAnchor + TurnStarted + SetTurn + AssistantMessage on real model work.
    {
        let (state, mut new_id) = make_probe_state();
        let m1 = map_event(state, &echo_probe(Some("acp-m1")), &mut new_id);
        assert!(
            m1.entries.is_empty(),
            "pre-turn probe echo must stay silent"
        );
        assert_eq!(m1.state.thread_state(), ThreadState::WaitingForReset);
        assert!(m1.state.is_waiting_for_reset());
        assert!(!m1.state.is_working_visible());
        assert!(!m1.state.is_in_scheduled_resume_turn());
        assert_eq!(m1.state.visible_turn_id(), None);
        let waiting = [Command::prompt_text(CommandId::new("cmd-probe"), "Resume")];
        assert!(
            !m1.state.is_between_turns(&waiting),
            "echoed probe must not report is_between_turns"
        );

        let m2 = map_event(m1.state, &turn_started, &mut new_id);
        assert!(m2.entries.is_empty());
        assert_eq!(m2.state.thread_state(), ThreadState::WaitingForReset);
        assert!(m2.state.is_in_scheduled_resume_turn());
        assert_eq!(m2.state.visible_turn_id(), None);

        let m3 = map_event(
            m2.state,
            &Event::new(EventKind::AssistantMessageStarted {
                message_id: MessageId::new("a1"),
            }),
            &mut new_id,
        );
        assert_eq!(
            m3.updates.scheduled_resume,
            Some(ScheduledResumeEvent::Resumed)
        );
        assert_eq!(m3.state.thread_state(), ThreadState::Working);
        assert!(m3.entries.iter().any(|e| matches!(
            &e.body,
            EntryBody::Patch {
                item_id,
                patch: Patch::SetAnchor { anchor },
            } if item_id.as_str() == "item-probe" && anchor.as_str() == "acp-m1"
        )));
        assert!(m3.entries.iter().any(|e| matches!(
            &e.body,
            EntryBody::Patch {
                item_id,
                patch: Patch::SetTurn { .. },
            } if item_id.as_str() == "item-probe"
        )));
    }

    // 2. Pre-TurnStarted UserMessage(cmd-probe) followed by a BackgroundWork Turn before the
    //    probe Turn: BackgroundWork runs visibly without stealing probe.item_id or committing probe.
    {
        let (state, mut new_id) = make_probe_state();
        let m1 = map_event(state, &echo_probe(Some("acp-m2")), &mut new_id);
        let m2 = map_event(m1.state, &bg_turn_start, &mut new_id);
        assert!(!m2.entries.is_empty());
        assert!(
            !m2.entries.iter().any(|e| matches!(
                &e.body,
                EntryBody::Patch {
                    item_id,
                    patch: Patch::SetTurn { .. },
                } if item_id.as_str() == "item-probe"
            )),
            "BackgroundWork Turn must not claim the buffered probe UserMessage"
        );
        assert!(m2.state.visible_turn_id().is_some());
        assert_eq!(m2.state.thread_state(), ThreadState::Working);

        let m3 = map_event(
            m2.state,
            &Event::new(EventKind::AssistantMessageStarted {
                message_id: MessageId::new("bg-a1"),
            }),
            &mut new_id,
        );
        assert!(m3.updates.scheduled_resume.is_none());
        assert!(m3.state.has_scheduled_resume());
        assert!(!m3.entries.is_empty());

        let m4 = map_event(m3.state, &turn_completed, &mut new_id);
        assert!(
            m4.entries
                .iter()
                .any(|e| e.turn_outcome() == Some(TurnOutcome::Completed))
        );
        assert_eq!(m4.state.thread_state(), ThreadState::WaitingForReset);
        assert!(m4.state.has_scheduled_resume());

        // Now the real probe Turn runs and commits with its buffered anchor and SetTurn.
        let m5 = map_event(m4.state, &turn_started, &mut new_id);
        assert!(m5.entries.is_empty());
        let m6 = map_event(
            m5.state,
            &Event::new(EventKind::AssistantMessageStarted {
                message_id: MessageId::new("probe-a1"),
            }),
            &mut new_id,
        );
        assert_eq!(
            m6.updates.scheduled_resume,
            Some(ScheduledResumeEvent::Resumed)
        );
        assert!(m6.entries.iter().any(|e| matches!(
            &e.body,
            EntryBody::Patch {
                item_id,
                patch: Patch::SetAnchor { anchor },
            } if item_id.as_str() == "item-probe" && anchor.as_str() == "acp-m2"
        )));
        assert!(m6.entries.iter().any(|e| matches!(
            &e.body,
            EntryBody::Patch {
                item_id,
                patch: Patch::SetTurn { .. },
            } if item_id.as_str() == "item-probe"
        )));
    }

    // 3. Pre-TurnStarted UserMessage(cmd-probe) when probe is already cancelled or refused must
    //    NOT set probe.in_turn, so a subsequent BackgroundWork Turn runs visibly.
    for already_cancelled in [true, false] {
        let (mut state, mut new_id) = make_probe_state();
        if already_cancelled {
            state.cancel_scheduled_resume();
            state.clear_usage_limit();
        } else {
            let refused = map_event(
                state,
                &Event::new(EventKind::UsageLimit {
                    limit: Some("five_hour".to_owned()),
                    resets_at: None,
                }),
                &mut new_id,
            );
            assert!(!refused.updates.usage_limit.unwrap().updates_thread);
            state = refused.state;
        }
        let m1 = map_event(state, &echo_probe(Some("acp-sup")), &mut new_id);
        assert!(m1.entries.is_empty());
        assert!(!m1.state.is_in_scheduled_resume_turn());

        let m2 = map_event(m1.state, &bg_turn_start, &mut new_id);
        assert!(!m2.entries.is_empty());
        let m3 = map_event(
            m2.state,
            &Event::new(EventKind::AssistantMessageStarted {
                message_id: MessageId::new("bg-after-sup"),
            }),
            &mut new_id,
        );
        assert!(!m3.entries.is_empty());
        let m4 = map_event(m3.state, &turn_completed, &mut new_id);
        assert!(
            m4.entries
                .iter()
                .any(|e| e.turn_outcome() == Some(TurnOutcome::Completed))
        );
    }

    // 4. Pre-Turn UsageLimit (probe.refused && !probe.cancelled) followed by a visible
    //    BackgroundWork Turn settling the refused probe via UserMessage, SteerWithdrawalFinished,
    //    or MessageRefused: settles the refused probe (preserving retry backoff/exhaustion and
    //    returning to WaitingForReset once idle) WITHOUT overwriting BackgroundWork's clean
    //    TurnFinished(Completed) to Failed.
    for (label, settle_event) in [
        ("UserMessage", echo_probe(None)),
        (
            "SteerWithdrawalFinished",
            Event::new(EventKind::SteerWithdrawalFinished {
                steer: CommandId::new("cmd-probe"),
                outcome: WithdrawalOutcome::Withdrawn,
            }),
        ),
        (
            "MessageRefused",
            Event::new(EventKind::MessageRefused {
                command: Command::prompt_text(CommandId::new("cmd-probe"), "Resume"),
            }),
        ),
    ] {
        let (state, mut new_id) = make_probe_state();
        let m1 = map_event(
            state,
            &Event::new(EventKind::UsageLimit {
                limit: Some("five_hour".to_owned()),
                resets_at: None,
            }),
            &mut new_id,
        );
        let m2 = map_event(m1.state, &bg_turn_start, &mut new_id);
        let m3 = map_event(m2.state, &settle_event, &mut new_id);
        assert_eq!(
            m3.updates.withdrawn,
            [CommandId::new("cmd-probe")],
            "{label}"
        );
        assert_eq!(
            m3.updates.scheduled_resume,
            Some(ScheduledResumeEvent::UsageLimited {
                limit: Some("five_hour".to_owned()),
                resets_at: None,
            }),
            "{label}"
        );
        assert!(!m3.state.has_scheduled_resume(), "{label}");
        assert!(m3.state.is_usage_limited(), "{label}");
        assert_eq!(m3.state.thread_state(), ThreadState::Working, "{label}");

        let m4 = map_event(m3.state, &turn_completed, &mut new_id);
        assert!(
            m4.entries
                .iter()
                .any(|e| e.turn_outcome() == Some(TurnOutcome::Completed)),
            "{label}: BackgroundWork TurnFinished(Completed) must remain Completed"
        );
        assert!(
            !m4.entries
                .iter()
                .any(|e| e.turn_outcome() == Some(TurnOutcome::Failed)),
            "{label}: BackgroundWork TurnFinished(Completed) must not be overwritten to Failed"
        );
        assert_eq!(
            m4.state.thread_state(),
            ThreadState::WaitingForReset,
            "{label}: Thread must return to WaitingForReset once BackgroundWork finishes"
        );
        assert!(m4.state.is_usage_limited(), "{label}");
    }

    // 5. promote_scheduled_resume after pre-TurnStarted echo moves probe.item_id into echoed with
    //    turn_due = true so the Thread becomes Working and the next TurnStarted links SetTurn.
    {
        let (state, mut new_id) = make_probe_state();
        let m1 = map_event(state, &echo_probe(Some("acp-m3")), &mut new_id);
        let mut promoted_state = m1.state;
        let buffered = promoted_state.promote_scheduled_resume();
        assert_eq!(buffered.len(), 2, "UserMessage + SetAnchor");
        assert_eq!(promoted_state.thread_state(), ThreadState::Working);
        assert!(promoted_state.is_working_visible());
        let m2 = map_event(promoted_state, &turn_started, &mut new_id);
        assert!(m2.entries.iter().any(|e| matches!(
            &e.body,
            EntryBody::Patch {
                item_id,
                patch: Patch::SetTurn { .. },
            } if item_id.as_str() == "item-probe"
        )));
    }

    // 6. process_ended after pre-TurnStarted echo flushes buffered entries and synthesizes the
    //    failed Turn linking item-probe.
    {
        let (state, mut new_id) = make_probe_state();
        let m1 = map_event(state, &echo_probe(Some("acp-m4")), &mut new_id);
        let ended = process_ended(
            m1.state,
            TurnOutcome::Failed,
            &BTreeSet::new(),
            None,
            &mut new_id,
        );
        assert_eq!(
            ended.updates.scheduled_resume,
            Some(ScheduledResumeEvent::Failed)
        );
        assert!(ended.entries.iter().any(|e| matches!(
            &e.body,
            EntryBody::Patch {
                item_id,
                patch: Patch::SetTurn { .. },
            } if item_id.as_str() == "item-probe"
        )));
        assert!(
            ended
                .entries
                .iter()
                .any(|e| e.turn_outcome() == Some(TurnOutcome::Failed))
        );
    }

    // 7. Deferred cancel (`cancel_scheduled_resume_deferred`) leaves BackgroundWork undisturbed,
    //    signals `interrupt_cancelled_probe` once the probe opens its own Turn, and unscoped
    //    BackgroundWork `UsageLimit` marks `updates_thread == true`.
    {
        let (mut state, mut new_id) = make_probe_state();
        state.cancel_scheduled_resume_deferred();
        let m1 = map_event(state, &bg_turn_start, &mut new_id);
        assert!(!m1.updates.interrupt_cancelled_probe);
        let m_limit = map_event(
            m1.state,
            &Event::new(EventKind::UsageLimit {
                limit: Some("five_hour".to_owned()),
                resets_at: Some(HarnessTimestamp::from_unix_millis(50_000)),
            }),
            &mut new_id,
        );
        let limit_update = m_limit.updates.usage_limit.expect("usage_limit update");
        assert!(
            limit_update.updates_thread,
            "unscoped BackgroundWork UsageLimit must update thread resets_at"
        );
        let m2 = map_event(m_limit.state, &turn_completed, &mut new_id);
        assert!(!m2.updates.interrupt_cancelled_probe);
        assert!(
            m2.entries
                .iter()
                .any(|e| e.turn_outcome() == Some(TurnOutcome::Failed)),
            "BackgroundWork Turn that itself hit UsageLimit must finish Failed"
        );
        assert_eq!(m2.state.thread_state(), ThreadState::WaitingForReset);
        let m3 = map_event(m2.state, &turn_started, &mut new_id);
        assert!(m3.entries.is_empty());
        assert!(
            m3.updates.interrupt_cancelled_probe,
            "deferred cancelled probe entering TurnStarted must request Interrupt"
        );
    }
}

fn step_with(
    state: MappingState,
    event: Event,
    new_id: &mut impl FnMut() -> Ulid,
) -> (MappingState, StateUpdates) {
    let mapped = map_event(state, &event, new_id);
    (mapped.state, mapped.updates)
}

#[test]
fn suggested_reply_updates_only_unscoped_non_blank_and_is_ignored_on_external_catch_up() {
    let mut new_id = sequential_ids();
    let state = MappingState::new(0);
    let state_before = state.thread_state();

    let mapped = map_event(
        state.clone(),
        &Event::new(EventKind::SuggestedReply {
            text: "Write tests".to_owned(),
        }),
        &mut new_id,
    );
    assert!(mapped.entries.is_empty());
    assert!(mapped.session.is_none());
    assert_eq!(mapped.state.thread_state(), state_before);
    assert_eq!(
        mapped.updates.suggested_reply.as_deref(),
        Some("Write tests")
    );
    assert!(!mapped.updates.owner_activity);

    let scoped = map_event(
        mapped.state.clone(),
        &Event::new(EventKind::SuggestedReply {
            text: "From subagent".to_owned(),
        })
        .with_scope(SubagentScope::new("sub-1")),
        &mut new_id,
    );
    assert!(scoped.entries.is_empty());
    assert!(scoped.updates.is_empty());

    let blank = map_event(
        mapped.state,
        &Event::new(EventKind::SuggestedReply {
            text: " \t\n ".to_owned(),
        }),
        &mut new_id,
    );
    assert!(blank.entries.is_empty());
    assert!(blank.updates.is_empty());

    let ext = map_external_events(
        state,
        &[SessionEvent {
            timestamp: None,
            event: Event::new(EventKind::SuggestedReply {
                text: "External suggestion".to_owned(),
            }),
        }],
        &ToolImages::default(),
        Timestamp::from_unix_millis(1_000).unwrap(),
        &mut new_id,
    );
    assert!(ext.entries.is_empty());
}

#[test]
fn late_suggested_reply_is_ignored_while_working_pending_or_in_scheduled_resume() {
    let mut new_id = sequential_ids();
    let suggestion = Event::new(EventKind::SuggestedReply {
        text: "Stale suggestion".to_owned(),
    });

    // Pending sent message (`is_working() == true` via `accepted`).
    let mut with_pending = MappingState::new(0);
    with_pending.user_message_accepted(CommandId::new("cmd-1"), ItemId::new("item-1"));
    let mapped = map_event(with_pending, &suggestion, &mut new_id);
    assert!(mapped.entries.is_empty());
    assert!(mapped.updates.is_empty());

    // Active Turn (`is_working() == true` via `turn_id`).
    let in_turn = map_event(
        MappingState::new(0),
        &Event::new(EventKind::TurnStarted {
            cause: TurnCause::Message,
        }),
        &mut new_id,
    )
    .state;
    let mapped = map_event(in_turn, &suggestion, &mut new_id);
    assert!(mapped.entries.is_empty());
    assert!(mapped.updates.is_empty());

    // Scheduled resume probe active (`has_scheduled_resume() == true`).
    let mut with_probe = MappingState::new(0);
    with_probe.begin_scheduled_resume(
        CommandId::new("cmd-probe"),
        ItemId::new("item-probe"),
        stead_daemon::mapper::MappedEntry {
            turn_id: None,
            body: EntryBody::Create {
                item: Item {
                    id: ItemId::new("item-probe"),
                    turn_id: None,
                    scope: None,
                    session_index: 0,
                    anchor: None,
                    origin: Origin::Live,
                    rewound_by: None,
                    resolution: None,
                    kind: ItemKind::UserMessage {
                        text: "Resume".to_owned(),
                        attachments: Vec::new(),
                        withdrawn: false,
                        sender: None,
                    },
                },
            },
        },
    );
    let mapped = map_event(with_probe, &suggestion, &mut new_id);
    assert!(mapped.entries.is_empty());
    assert!(mapped.updates.is_empty());
}

/// A scheduled resume that has begun, on a Harness that doesn't say when the agent reads a steer.
fn resuming(new_id: &mut impl FnMut() -> Ulid) -> MappingState {
    let session = Event::new(EventKind::SessionStarted {
        session_id: NativeSessionId::new("session"),
        harness_version: None,
        capabilities: Capabilities::empty(),
    });
    let mut state = map_event(MappingState::new(0), &session, new_id).state;
    let item = Item {
        id: ItemId::new("resume-item"),
        turn_id: None,
        scope: None,
        session_index: 0,
        anchor: None,
        origin: Origin::Live,
        rewound_by: None,
        resolution: None,
        kind: ItemKind::UserMessage {
            text: "Resume".to_owned(),
            attachments: Vec::new(),
            withdrawn: false,
            sender: None,
        },
    };
    state.begin_scheduled_resume(
        CommandId::new("cmd-probe"),
        ItemId::new("resume-item"),
        MappedEntry {
            turn_id: None,
            body: EntryBody::Create { item },
        },
    );
    state
}

fn resume_echo() -> Event {
    let mut echo = echo("cmd-probe");
    echo.anchor = Some(Anchor::claude_uuid("echo-uuid"));
    echo
}

fn turn_finished(outcome: HarnessOutcome) -> Event {
    Event::new(EventKind::TurnFinished { outcome })
}

/// Checks that `entries` give the scheduled resume's message the Turn they start, once and before
/// that Turn ends.
fn assert_resume_message_gets_its_turn(entries: &[MappedEntry], label: &str) {
    let position = |wanted: &dyn Fn(&MappedEntry) -> bool| {
        let found = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| wanted(entry));
        let found: Vec<usize> = found.map(|(position, _)| position).collect();
        assert_eq!(found.len(), 1, "{label}: {entries:#?}");
        found[0]
    };
    let started = position(
        &|entry| matches!(&entry.body, EntryBody::Create { item } if matches!(item.kind, ItemKind::TurnStarted { .. })),
    );
    let turn = entries[started].turn_id.clone().expect("a Turn id");
    let given = position(&|entry| {
        matches!(
            &entry.body,
            EntryBody::Patch { item_id, patch: Patch::SetTurn { turn_id } }
                if item_id.as_str() == "resume-item" && *turn_id == turn
        )
    });
    if let Some(finished) = entries.iter().position(|e| e.turn_outcome().is_some()) {
        assert!(started < given && given < finished, "{label}: {entries:#?}");
        assert_eq!(entries[finished].turn_id, Some(turn), "{label}");
    }
}

#[test]
fn a_scheduled_resume_message_gets_its_turn_when_the_turn_ends_before_its_echo() {
    // `None` is the end of the process.
    let ends = [
        ("the process ends", None),
        (
            "the Turn fails",
            Some(HarnessOutcome::Failed {
                error: "boom".to_owned(),
            }),
        ),
        ("the Turn completes", Some(HarnessOutcome::Completed)),
    ];
    for (label, end) in ends {
        let mut new_id = sequential_ids();
        let state = resuming(&mut new_id);
        let started = map_event(state, &turn_started(), &mut new_id);
        let ended = match end {
            None => process_ended(
                started.state,
                TurnOutcome::Failed,
                &BTreeSet::new(),
                None,
                &mut new_id,
            ),
            Some(outcome) => map_event(started.state, &turn_finished(outcome), &mut new_id),
        };
        assert_resume_message_gets_its_turn(&ended.entries, label);
        assert_eq!(ended.state.thread_state(), ThreadState::Idle, "{label}");
    }
}

#[test]
fn a_scheduled_resume_lost_with_the_process_before_its_turn_is_not_the_users_activity() {
    // A Harness may echo a message before its Turn starts.
    for (label, echoed) in [("not echoed", false), ("echoed", true)] {
        let mut new_id = sequential_ids();
        let mut state = resuming(&mut new_id);
        if echoed {
            state = map_event(state, &resume_echo(), &mut new_id).state;
        }
        let kept = BTreeSet::new();
        let ended = process_ended(state, TurnOutcome::Failed, &kept, None, &mut new_id);
        assert_resume_message_gets_its_turn(&ended.entries, label);
        assert!(!ended.updates.owner_activity, "{label}");
        assert!(!ended.state.is_working(), "{label}");
        // The Turn is one for a message from Stead, so it names no Thread.
        let title = Event::new(EventKind::TitleChanged {
            title: "Resume".to_owned(),
        });
        let titled = map_event(ended.state, &title, &mut new_id);
        assert_eq!(titled.updates.title, None, "{label}");
    }
}

#[test]
fn a_scheduled_resume_message_gets_a_turn_when_the_harness_reports_only_its_end() {
    let mut new_id = sequential_ids();
    let state = resuming(&mut new_id);
    assert!(!state.is_owner_turn());
    let ended = map_event(
        state,
        &turn_finished(HarnessOutcome::Completed),
        &mut new_id,
    );
    assert_resume_message_gets_its_turn(&ended.entries, "no TurnStarted");
    assert_eq!(ended.state.thread_state(), ThreadState::Idle);
}

#[test]
fn a_scheduled_resume_message_echoed_into_a_turn_of_the_harness_gets_it_when_that_ends() {
    let mut new_id = sequential_ids();
    let state = resuming(&mut new_id);
    let started = Event::new(EventKind::TurnStarted {
        cause: TurnCause::Harness,
    });
    let started = map_event(state, &started, &mut new_id);
    let echoed = map_event(started.state, &resume_echo(), &mut new_id);
    let ended = map_event(
        echoed.state,
        &turn_finished(HarnessOutcome::Completed),
        &mut new_id,
    );
    assert_resume_message_gets_its_turn(&ended.entries, "unconfirmed echo");
}

#[test]
fn a_scheduled_resume_message_echoed_late_is_neither_written_again_nor_the_users() {
    // The echo is late once the agent has worked on the message, or its Turn has ended.
    for (with_work, after_the_turn) in [(true, false), (true, true), (false, true)] {
        let label = format!("with_work: {with_work}, after_the_turn: {after_the_turn}");
        let mut new_id = sequential_ids();
        let state = resuming(&mut new_id);
        let mut state = map_event(state, &turn_started(), &mut new_id).state;
        let mut entries = Vec::new();
        if with_work {
            let work = Event::new(EventKind::AssistantMessageStarted {
                message_id: MessageId::new("m1"),
            });
            let worked = map_event(state, &work, &mut new_id);
            // The agent has read what it works on.
            assert_resume_message_gets_its_turn(&worked.entries, &label);
            entries.extend(worked.entries);
            state = worked.state;
        }
        let finish = turn_finished(HarnessOutcome::Completed);
        if after_the_turn {
            let ended = map_event(state, &finish, &mut new_id);
            entries.extend(ended.entries);
            state = ended.state;
        }
        let echoed = map_event(state, &resume_echo(), &mut new_id);
        assert!(!echoed.updates.owner_activity, "{label}");
        assert!(
            matches!(
                patches(&echoed.entries)[..],
                [("resume-item", Patch::SetAnchor { .. })]
            ),
            "{label}: {:#?}",
            echoed.entries
        );
        assert_eq!(echoed.entries.len(), 1, "{label}");
        assert_eq!(echoed.entries[0].turn_id, None, "{label}");
        entries.extend(echoed.entries);
        state = echoed.state;
        if !after_the_turn {
            let ended = map_event(state, &finish, &mut new_id);
            entries.extend(ended.entries);
            state = ended.state;
        }
        assert_resume_message_gets_its_turn(&entries, &label);
        assert_eq!(state.thread_state(), ThreadState::Idle, "{label}");
        // The Turn stays one for a message from Stead, so it names no Thread.
        let title = Event::new(EventKind::TitleChanged {
            title: "Resume".to_owned(),
        });
        let titled = map_event(state, &title, &mut new_id);
        assert_eq!(titled.updates.title, None, "{label}");
    }
}

#[test]
fn a_steer_after_the_work_on_an_unechoed_scheduled_resume_is_read_when_the_turn_ends() {
    let mut new_id = sequential_ids();
    let state = resuming(&mut new_id);
    let state = map_event(state, &turn_started(), &mut new_id).state;
    let work = Event::new(EventKind::AssistantMessageStarted {
        message_id: MessageId::new("m1"),
    });
    let mut state = map_event(state, &work, &mut new_id).state;
    state.user_message_accepted(CommandId::new("cmd-steer"), ItemId::new("steer"));
    // The resume's message opened the Turn, so this one isn't taken for it.
    let echoed = map_event(state, &echo("cmd-steer"), &mut new_id);
    assert_eq!(patches(&echoed.entries), []);
    let finish = turn_finished(HarnessOutcome::Completed);
    let ended = map_event(echoed.state, &finish, &mut new_id);
    assert!(
        patches(&ended.entries)
            .iter()
            .any(|(id, patch)| *id == "steer" && matches!(patch, Patch::SetTurn { .. }))
    );
}

#[test]
fn a_message_the_user_sends_the_harness_while_a_scheduled_resume_is_armed_is_theirs() {
    let mut new_id = sequential_ids();
    let state = resuming(&mut new_id);
    let typed = Event::new(EventKind::UserMessage {
        command_id: None,
        content: vec![ContentBlock::text("Hello")],
    });
    assert!(map_event(state, &typed, &mut new_id).updates.owner_activity);
}

/// Checks that a late echo of the scheduled resume only anchors it without marking owner activity.
fn assert_late_resume_echo(
    state: MappingState,
    new_id: &mut impl FnMut() -> Ulid,
    entries: &mut Vec<MappedEntry>,
    label: &str,
) -> MappingState {
    let echoed = map_event(state, &resume_echo(), new_id);
    assert!(!echoed.updates.owner_activity, "{label}");
    assert!(
        matches!(
            patches(&echoed.entries)[..],
            [("resume-item", Patch::SetAnchor { .. })]
        ),
        "{label}: {:#?}",
        echoed.entries
    );
    assert_eq!(echoed.entries.len(), 1, "{label}");
    assert_eq!(echoed.entries[0].turn_id, None, "{label}");
    entries.extend(echoed.entries);
    echoed.state
}

fn assert_stead_title_suppressed(
    state: MappingState,
    new_id: &mut impl FnMut() -> Ulid,
    label: &str,
) {
    let title = Event::new(EventKind::TitleChanged {
        title: "Resume".to_owned(),
    });
    assert_eq!(
        map_event(state, &title, new_id).updates.title,
        None,
        "{label}"
    );
}

#[test]
fn a_scheduled_resume_promoted_in_turn_gets_its_turn_when_the_turn_fails_before_the_echo() {
    for echo_after_finish in [false, true] {
        let label = format!("echo_after_finish: {echo_after_finish}");
        let mut new_id = sequential_ids();
        let state = resuming(&mut new_id);
        let mut state = map_event(state, &turn_started(), &mut new_id).state;
        let mut entries = state.promote_scheduled_resume();
        assert_eq!(state.thread_state(), ThreadState::Working, "{label}");

        let finish = turn_finished(HarnessOutcome::Failed {
            error: "boom".to_owned(),
        });
        if echo_after_finish {
            let ended = map_event(state, &finish, &mut new_id);
            assert_eq!(ended.state.thread_state(), ThreadState::Idle, "{label}");
            entries.extend(ended.entries);
            state = ended.state;
        }

        state = assert_late_resume_echo(state, &mut new_id, &mut entries, &label);

        if !echo_after_finish {
            let ended = map_event(state, &finish, &mut new_id);
            assert_eq!(ended.state.thread_state(), ThreadState::Idle, "{label}");
            entries.extend(ended.entries);
            state = ended.state;
        }

        assert_resume_message_gets_its_turn(&entries, &label);
        assert_eq!(state.thread_state(), ThreadState::Idle, "{label}");
        assert_stead_title_suppressed(state, &mut new_id, &label);
    }
}

#[test]
fn a_scheduled_resume_promoted_before_its_turn_gets_that_turn_when_it_ends_without_echo() {
    let label = "promoted before TurnStarted";
    let mut new_id = sequential_ids();
    let mut state = resuming(&mut new_id);
    let mut entries = state.promote_scheduled_resume();
    assert_eq!(state.thread_state(), ThreadState::Working);

    let started = map_event(state, &turn_started(), &mut new_id);
    entries.extend(started.entries);
    let ended = map_event(
        started.state,
        &turn_finished(HarnessOutcome::Failed {
            error: "boom".to_owned(),
        }),
        &mut new_id,
    );
    assert_eq!(ended.state.thread_state(), ThreadState::Idle);
    entries.extend(ended.entries);

    let state = assert_late_resume_echo(ended.state, &mut new_id, &mut entries, label);
    assert_resume_message_gets_its_turn(&entries, label);
    assert_stead_title_suppressed(state, &mut new_id, label);
}

#[test]
fn an_already_echoed_scheduled_resume_promoted_in_turn_keeps_its_single_turn_assignment() {
    for cause in [TurnCause::Message, TurnCause::Harness] {
        let label = format!("cause: {cause:?}");
        let mut new_id = sequential_ids();
        let state = resuming(&mut new_id);
        let started = map_event(
            state,
            &Event::new(EventKind::TurnStarted { cause }),
            &mut new_id,
        );
        let echoed = map_event(started.state, &resume_echo(), &mut new_id);
        let mut state = echoed.state;
        let mut entries = state.promote_scheduled_resume();
        let ended = map_event(
            state,
            &turn_finished(HarnessOutcome::Completed),
            &mut new_id,
        );
        assert_eq!(ended.state.thread_state(), ThreadState::Idle, "{label}");
        entries.extend(ended.entries);
        assert_resume_message_gets_its_turn(&entries, &label);
        assert_eq!(
            entries
                .iter()
                .filter(|e| matches!(
                    &e.body,
                    EntryBody::Patch {
                        item_id,
                        patch: Patch::SetAnchor { .. },
                    } if item_id.as_str() == "resume-item"
                ))
                .count(),
            1,
            "{label}"
        );
    }
}

#[test]
fn a_promoted_scheduled_resume_reports_unread_when_the_process_ends_mid_turn_without_echo() {
    for promote_in_turn in [true, false] {
        let label = format!("promote_in_turn: {promote_in_turn}");
        let mut new_id = sequential_ids();
        let mut state = resuming(&mut new_id);
        let mut entries = Vec::new();
        if promote_in_turn {
            let started = map_event(state, &turn_started(), &mut new_id);
            state = started.state;
            entries.extend(state.promote_scheduled_resume());
        } else {
            entries.extend(state.promote_scheduled_resume());
            let started = map_event(state, &turn_started(), &mut new_id);
            state = started.state;
            entries.extend(started.entries);
        }
        let ended = process_ended(
            state,
            TurnOutcome::Failed,
            &BTreeSet::new(),
            None,
            &mut new_id,
        );
        assert_eq!(
            ended.updates.unread_from_stead,
            [ItemId::new("resume-item")],
            "{label}"
        );
        assert_eq!(ended.state.thread_state(), ThreadState::Idle, "{label}");
        entries.extend(ended.entries);
        assert_resume_message_gets_its_turn(&entries, &label);
    }
}

#[test]
fn a_pre_turn_promoted_resume_settled_on_turn_finished_clears_a_pending_withdrawal() {
    let mut new_id = sequential_ids();
    let mut state = resuming(&mut new_id);
    let mut entries = state.promote_scheduled_resume();
    let started = map_event(state, &turn_started(), &mut new_id);
    entries.extend(started.entries);
    let mut state = started.state;
    state.withdraw_to_queue(CommandId::new("cmd-probe"));
    let ended = map_event(
        state,
        &turn_finished(HarnessOutcome::Failed {
            error: "boom".to_owned(),
        }),
        &mut new_id,
    );
    assert!(ended.updates.withdrawal_settled);
    assert_eq!(ended.state.withdrawing().count(), 0);
    assert_eq!(ended.state.thread_state(), ThreadState::Idle);
    entries.extend(ended.entries);
    assert_resume_message_gets_its_turn(&entries, "settled with pending withdrawal");

    // If the process ends while a withdrawal is still pending, it withdraws instead of settling.
    let mut new_id = sequential_ids();
    let mut state = resuming(&mut new_id);
    let _ = state.promote_scheduled_resume();
    let mut state = map_event(state, &turn_started(), &mut new_id).state;
    state.withdraw_to_queue(CommandId::new("cmd-probe"));
    let ended = process_ended(
        state,
        TurnOutcome::Failed,
        &BTreeSet::new(),
        None,
        &mut new_id,
    );
    assert_eq!(ended.updates.requeued, [ItemId::new("resume-item")]);
    assert!(
        patches(&ended.entries)
            .iter()
            .any(|(id, patch)| *id == "resume-item" && matches!(patch, Patch::Withdraw))
    );
    assert_eq!(ended.state.withdrawing().count(), 0);
    assert_eq!(ended.state.thread_state(), ThreadState::Idle);

    // A TooLate withdrawal cleared when settling on process end still reports withdrawal_settled.
    let mut new_id = sequential_ids();
    let mut state = resuming(&mut new_id);
    let _ = state.promote_scheduled_resume();
    let mut state = map_event(state, &turn_started(), &mut new_id).state;
    state.withdraw_to_queue(CommandId::new("cmd-probe"));
    let state = map_event(
        state,
        &Event::new(EventKind::SteerWithdrawalFinished {
            steer: CommandId::new("cmd-probe"),
            outcome: WithdrawalOutcome::AlreadyRead,
        }),
        &mut new_id,
    )
    .state;
    let ended = process_ended(
        state,
        TurnOutcome::Failed,
        &BTreeSet::new(),
        None,
        &mut new_id,
    );
    assert!(ended.updates.withdrawal_settled);
    assert_eq!(
        ended.updates.unread_from_stead,
        [ItemId::new("resume-item")]
    );
    assert_eq!(ended.state.thread_state(), ThreadState::Idle);
}
