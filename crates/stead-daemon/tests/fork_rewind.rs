//! Thread Fork and conversation Rewind (native and Handoff) at Seam 1: `stead-client` against a
//! real Steady, real `steady hold` holders, and `stead-fake-harness` as Claude and pi.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use common::claude::{
    FakeClaude, Follower, on_profile, outcomes, says, session_after, shape, turns,
};
use common::diagnostics::WaitForNoProcess;
use common::pi::{FakePi, pi_scenario};
use common::{Home, outcome, wait_for, wait_for_or};
use serde_json::{Value, json};
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{Action, HoldSpec, ModelOptionSpec, Scenario, TurnSpec, TurnUsageSpec};
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, ResponseBody, RewindMode};
use stead_protocol::thread::{
    AccessLevel, ModelOptionValue, THREAD_RECORD_KIND, ThreadOptions, ThreadParent, ThreadState,
};
use stead_protocol::thread_log::{HandoffReason, Item, ItemId, ItemKind, ThreadId, TurnOutcome};

const WORK_PROFILE: &str = r#"
    [profiles.work]
    harness = "claude"
    home = "~/.claude-work"
"#;

fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

fn find_assistant(items: &[Item], text: &str) -> Item {
    items
        .iter()
        .find(|item| matches!(&item.kind, ItemKind::AssistantMessage { text: t } if t == text))
        .unwrap_or_else(|| panic!("missing assistant message {text:?} in {:#?}", shape(items)))
        .clone()
}

fn find_user(items: &[Item], text: &str) -> Item {
    items
        .iter()
        .find(|item| matches!(&item.kind, ItemKind::UserMessage { text: t, .. } if t == text))
        .unwrap_or_else(|| panic!("missing user message {text:?} in {:#?}", shape(items)))
        .clone()
}

fn handoffs(items: &[Item]) -> Vec<(Option<u32>, u32, HandoffReason, u64)> {
    items
        .iter()
        .filter_map(|item| match item.kind {
            ItemKind::Handoff {
                from_session_index,
                to_session_index,
                reason,
                digest_tokens,
            } => Some((from_session_index, to_session_index, reason, digest_tokens)),
            _ => None,
        })
        .collect()
}

#[test]
fn claude_native_fork_translates_anchors_and_inherits_options() {
    let home = Home::new();
    let claude_home = home.claude().with_file_name("claude-home");
    home.configure(&format!(
        "[profiles.claude]\nharness = \"claude\"\nhome = \"{}\"\n",
        claude_home.display()
    ));
    let mut initial_scenario = turns(&["First answer", "Second answer"]);
    initial_scenario.initialize.current_permission_mode = "acceptEdits".to_owned();
    let claude = FakeClaude::install(&home, &initial_scenario);
    let _steady = home.start(options(&home));

    let parent_options = ThreadOptions {
        profile: Some("claude".to_owned()),
        model: Some("claude-opus-4-6".to_owned()),
        effort: Some("high".to_owned()),
        model_options: BTreeMap::new(),
        access_level: Some(AccessLevel::AutoAcceptEdits),
        plan_mode: Some(true),
    };
    let parent = Follower::of_a_new_thread_with(home.connect().0, Some(parent_options));
    parent.send("First question");
    parent.wait_for_turns(1);
    parent.send("Second question");
    let parent_items = parent.wait_for_turns(2);
    assert_eq!(outcomes(&parent_items), [TurnOutcome::Completed; 2]);

    let turn1_user = find_user(&parent_items, "First question");
    let turn1_asst = find_assistant(&parent_items, "First answer");
    let old_user_uuid = turn1_user
        .anchor
        .as_ref()
        .expect("Turn 1 user message has a Claude UUID anchor")
        .as_str()
        .to_owned();
    let old_asst_uuid = turn1_asst
        .anchor
        .as_ref()
        .expect("Turn 1 assistant message has a Claude UUID anchor")
        .as_str()
        .to_owned();

    let parent_launch_args = claude.launches()[0].1.clone();
    let parent_session_id = session_after(&parent_launch_args, "--session-id").unwrap();

    // Fork at Turn 1's assistant message (before Turn 2).
    let forked_thread = parent.fork(turn1_asst.id.clone(), Some("Branch A"));
    assert_eq!(forked_thread.title.as_deref(), Some("Branch A"));
    assert_eq!(forked_thread.state, ThreadState::Idle);
    assert_eq!(forked_thread.profile, "claude");
    assert_eq!(forked_thread.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(forked_thread.effort.as_deref(), Some("high"));
    assert_eq!(forked_thread.access_level, AccessLevel::AutoAcceptEdits);
    assert!(forked_thread.plan_mode);
    assert_eq!(
        forked_thread.parent,
        Some(Box::new(ThreadParent::Fork {
            thread_id: parent.thread_id.clone(),
            item_id: turn1_asst.id.clone(),
        }))
    );

    let fork = Follower::follow(home.connect().0, forked_thread.id.clone());
    let initial_items = fork.wait_until("initial fork log", |items| !items.is_empty());

    // Log starts with `fork_origin`, followed by copies of Turn 1 only, with Turn 1 closed and no
    // `handoff` marker.
    assert_eq!(
        initial_items[0].kind,
        ItemKind::ForkOrigin {
            parent_thread_id: parent.thread_id.clone(),
            parent_item_id: turn1_asst.id.clone(),
        }
    );
    assert!(handoffs(&initial_items).is_empty());
    assert!(
        !shape(&initial_items)
            .iter()
            .any(|line| line.contains("Second")),
        "items after fork point must not be copied: {:#?}",
        shape(&initial_items)
    );
    let copied_user = find_user(&initial_items, "First question");
    let copied_asst = find_assistant(&initial_items, "First answer");
    assert_ne!(copied_user.id, turn1_user.id);
    assert_ne!(copied_asst.id, turn1_asst.id);
    assert_eq!(copied_user.session_index, 0);
    assert_eq!(copied_asst.session_index, 0);
    assert!(
        copied_user.turn_id.is_some(),
        "copied live user message must keep its turn_id so the Fork starts idle"
    );
    assert_eq!(outcomes(&initial_items), [TurnOutcome::Completed]);
    assert_eq!(
        copied_user.anchor.as_ref().map(|a| a.as_str()),
        Some(old_user_uuid.as_str())
    );
    assert_eq!(
        copied_asst.anchor.as_ref().map(|a| a.as_str()),
        Some(old_asst_uuid.as_str())
    );

    // When the forked Claude process launches with `--fork-session`, write a forked transcript
    // into the isolated profile home containing remapped `forkedFrom` UUIDs so
    // `ClaudeReader::fork_anchor_map` translates them.
    let new_user_uuid = "11111111-1111-4000-8000-000000000001";
    let new_asst_uuid = "22222222-2222-4000-8000-000000000002";
    let claude_home_str = claude_home.display();
    claude.on_launch(&format!(
        r#"fork_session=0
parent=""
sid=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --fork-session) fork_session=1 ;;
        --resume) shift; parent="$1" ;;
        --session-id) shift; sid="$1" ;;
    esac
    shift
done
if [ "$fork_session" -eq 1 ] && [ -n "$sid" ]; then
    mkdir -p "{claude_home_str}/projects/test"
    cat > "{claude_home_str}/projects/test/$sid.jsonl" <<EOF
{{"type":"user","uuid":"{new_user_uuid}","parentUuid":null,"sessionId":"$sid","version":"2.1.350","timestamp":"2026-12-27T00:00:00Z","message":{{"role":"user","content":"First question"}},"forkedFrom":{{"sessionId":"$parent","messageUuid":"{old_user_uuid}"}}}}
{{"type":"assistant","uuid":"{new_asst_uuid}","parentUuid":"{new_user_uuid}","sessionId":"$sid","version":"2.1.350","timestamp":"2026-12-27T00:00:01Z","message":{{"id":"msg_1","role":"assistant","content":[{{"type":"text","text":"First answer"}}]}},"forkedFrom":{{"sessionId":"$parent","messageUuid":"{old_asst_uuid}"}}}}
EOF
fi"#
    ));

    let mut fork_turns = turns(&["Fork reply", "After rewind reply"]);
    fork_turns.initialize.current_permission_mode = "acceptEdits".to_owned();
    claude.script(&fork_turns);
    fork.send("Fork follow-up");
    let after_fork_turn = fork.wait_for_turns(2);
    assert_eq!(outcomes(&after_fork_turn), [TurnOutcome::Completed; 2]);

    // Verify native Claude fork launch flags and absence of Handoff digest.
    let launches = claude.launches();
    assert_eq!(launches.len(), 2, "{launches:#?}");
    let fork_args = &launches[1].1;
    assert!(fork_args.contains("--fork-session"), "{fork_args}");
    assert_eq!(
        session_after(fork_args, "--resume").as_deref(),
        Some(parent_session_id.as_str())
    );
    assert_eq!(
        session_after(fork_args, "--resume-session-at").as_deref(),
        Some(old_asst_uuid.as_str())
    );
    let fork_session_id = session_after(fork_args, "--session-id").unwrap();
    assert_ne!(fork_session_id, parent_session_id);
    assert_eq!(
        claude.received().last().map(String::as_str),
        Some("Fork follow-up"),
        "native fork must not prepend a Handoff digest"
    );

    // Verify Steady applied Claude's anchor translation map to the copied items.
    let translated_user = find_user(&after_fork_turn, "First question");
    let translated_asst = find_assistant(&after_fork_turn, "First answer");
    assert_eq!(
        translated_user.anchor.as_ref().map(|a| a.as_str()),
        Some(new_user_uuid)
    );
    assert_eq!(
        translated_asst.anchor.as_ref().map(|a| a.as_str()),
        Some(new_asst_uuid)
    );

    // Verify a subsequent native Rewind on the Fork uses the translated anchor.
    fork.rewind(translated_asst.id.clone());
    fork.send("After rewind");
    fork.wait_for_turns(3);
    let launches = claude.launches();
    assert_eq!(launches.len(), 3, "{launches:#?}");
    assert_eq!(
        session_after(&launches[2].1, "--resume").as_deref(),
        Some(fork_session_id.as_str())
    );
    assert_eq!(
        session_after(&launches[2].1, "--resume-session-at").as_deref(),
        Some(new_asst_uuid)
    );
}

#[test]
fn pi_native_fork_preserves_entry_ids_and_falls_back_to_handoff_when_cut_fails() {
    let home = Home::new();
    let pi = FakePi::install(&home, &pi_scenario(&["R1", "R2"]));
    let _steady = home.start(options(&home));

    let parent = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("pi")));
    parent.send("P1");
    parent.wait_for_turns(1);
    parent.send("P2");
    let parent_items = parent.wait_for_turns(2);

    let turn1_asst = find_assistant(&parent_items, "R1");
    let turn1_entry = turn1_asst
        .anchor
        .as_ref()
        .expect("pi assistant message has an entry id")
        .as_str()
        .to_owned();
    let parent_session_id = session_after(&pi.launches()[0].1, "--session-id").unwrap();

    // 1. Successful native pi fork: preserves entry ids, cuts via `/stead-rewind`, no Handoff.
    let native_fork_thread = parent.fork(turn1_asst.id.clone(), None);
    let native_fork = Follower::follow(home.connect().0, native_fork_thread.id);
    let initial = native_fork.wait_until("fork log", |items| !items.is_empty());
    assert!(handoffs(&initial).is_empty());
    assert_eq!(
        find_assistant(&initial, "R1")
            .anchor
            .as_ref()
            .map(|a| a.as_str()),
        Some(turn1_entry.as_str())
    );

    // `FakePi` shares its crash-resume state file (`next_turn == 2` after the parent's 2 Turns),
    // so give the fork scenario 3 Turns so Turn index 2 answers the Fork's prompt while keeping
    // the parent's entry tree available for `/stead-rewind`.
    let mut fork_scenario = pi_scenario(&["R1", "R2", "Fork native reply"]);
    pi.script(&fork_scenario);
    native_fork.send("Continue native");
    let after_native = native_fork.wait_for_turns(2);
    assert_eq!(outcomes(&after_native), [TurnOutcome::Completed; 2]);
    assert!(handoffs(&after_native).is_empty());
    let launches = pi.launches();
    assert_eq!(
        session_after(&launches[1].1, "--fork").as_deref(),
        Some(parent_session_id.as_str())
    );
    assert!(pi.was_sent(&format!("/stead-rewind {turn1_entry}")));
    assert_eq!(
        pi.prompts().last().map(String::as_str),
        Some("Continue native")
    );

    // 2. Failed native pi fork cut -> falls back cleanly to a Handoff session and delivers the
    //    waiting prompt with the digest of the kept items.
    let fallback_thread = parent.fork(turn1_asst.id.clone(), None);
    let fallback = Follower::follow(home.connect().0, fallback_thread.id);
    fork_scenario = pi_scenario(&["Recovered via handoff"]);
    fork_scenario.pi.rewind_error = Some("extension cancelled fork cut".to_owned());
    // Use a fresh state file so the retry starts from turn 0 cleanly.
    fork_scenario.state_file = Some(home.claude().with_file_name("fake-pi-fallback-state.json"));
    pi.script(&fork_scenario);

    fallback.send("Recover after cut failure");
    let after_fallback = fallback.wait_for_turns(2);
    assert_eq!(outcomes(&after_fallback), [TurnOutcome::Completed; 2]);
    let fallback_handoffs = handoffs(&after_fallback);
    assert_eq!(fallback_handoffs.len(), 1);
    assert_eq!(fallback_handoffs[0].0, None);
    assert_eq!(fallback_handoffs[0].1, 1);
    assert_eq!(fallback_handoffs[0].2, HandoffReason::Fork);
    assert!(fallback_handoffs[0].3 > 0);

    let last_prompt = pi.prompts().pop().unwrap();
    assert!(last_prompt.starts_with("[Stead] "), "{last_prompt}");
    assert!(last_prompt.contains("User:\nP1"), "{last_prompt}");
    assert!(last_prompt.contains("Assistant:\nR1"), "{last_prompt}");
    assert!(!last_prompt.contains("P2"), "{last_prompt}");
    assert!(
        last_prompt.ends_with("Recover after cut failure"),
        "{last_prompt}"
    );
}

#[test]
fn handoff_fork_fallback_strips_anchors_and_sends_digest() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &turns(&["One"]));
    home.configure(WORK_PROFILE);
    let _steady = home.start(options(&home));

    let parent = Follower::of_a_new_thread(&home);
    parent.send("First on default home");
    let after_first = parent.wait_for_turns(1);
    let turn1_asst = find_assistant(&after_first, "One");
    assert!(turn1_asst.anchor.is_some());

    // Switch parent to another Continuation key (different Claude home), creating session 1.
    claude.script(&turns(&["Two"]));
    parent.set(on_profile("work"));
    home.wait_for_no_process();
    parent.send("Second on work home");
    parent.wait_for_turns(2);

    // Fork at Turn 1's item (belongs to session 0 whose Continuation key doesn't match parent's
    // current `work` profile): must strip anchors and start session 0 with a Fork Handoff.
    let forked_thread = parent.fork(turn1_asst.id.clone(), None);
    assert_eq!(forked_thread.profile, "work");
    let fork = Follower::follow(home.connect().0, forked_thread.id);
    let initial = fork.wait_until("handoff fork items", |items| !handoffs(items).is_empty());
    assert_eq!(
        initial[0].kind,
        ItemKind::ForkOrigin {
            parent_thread_id: parent.thread_id.clone(),
            parent_item_id: turn1_asst.id.clone(),
        }
    );
    assert!(
        initial.iter().all(|item| item.anchor.is_none()),
        "Handoff fork must strip all anchors: {initial:#?}"
    );
    let recorded = handoffs(&initial);
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, None);
    assert_eq!(recorded[0].1, 0);
    assert_eq!(recorded[0].2, HandoffReason::Fork);
    assert!(recorded[0].3 > 0);

    // Sending a message launches a new session (no `--fork-session`) with the Fork digest.
    claude.script(&turns(&["Fork reply"]));
    fork.send("Continue on work");
    let after = fork.wait_for_turns(2);
    assert_eq!(outcomes(&after), [TurnOutcome::Completed; 2]);
    let launches = claude.launches();
    let fork_args = &launches.last().unwrap().1;
    assert!(!fork_args.contains("--fork-session"), "{fork_args}");
    assert!(fork_args.contains("--session-id"), "{fork_args}");
    let prompt = claude.received().pop().unwrap();
    assert!(prompt.starts_with("[Stead] "), "{prompt}");
    assert!(prompt.contains("First on default home"), "{prompt}");
    assert!(prompt.contains("One"), "{prompt}");
    assert!(!prompt.contains("Second on work home"), "{prompt}");
    assert!(prompt.ends_with("Continue on work"), "{prompt}");
}

#[test]
fn claude_native_rewind_keeps_rewound_items_running_and_idle() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &turns(&["Reply 1", "Reply 2"]));
    let steady = home.start(options(&home));

    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    thread.wait_for_turns(1);
    thread.send("Second");
    let items = thread.wait_for_turns(2);
    assert_eq!(outcomes(&items), [TurnOutcome::Completed; 2]);

    let turn1_user = find_user(&items, "First");
    let turn1_asst = find_assistant(&items, "Reply 1");
    let turn2_user = find_user(&items, "Second");
    let turn2_asst = find_assistant(&items, "Reply 2");
    let turn1_asst_uuid = turn1_asst.anchor.as_ref().unwrap().as_str().to_owned();
    let turn1_user_uuid = turn1_user.anchor.as_ref().unwrap().as_str().to_owned();
    let session_id = session_after(&claude.launches()[0].1, "--session-id").unwrap();

    // 1. Rewind while Claude process is running: marks Turn 2 rewound, keeps all items in log,
    //    ends the old process via `RewindTo`, and launches the next Turn with `--resume-session-at`.
    let rewind_1 = thread.rewind(turn1_asst.id.clone());
    home.wait_for_no_process();

    let after_rewind_1 = thread.wait_until("rewind 1 patches applied", |items| {
        items
            .iter()
            .any(|item| item.id == turn2_asst.id && item.rewound_by.as_ref() == Some(&rewind_1))
    });
    assert!(handoffs(&after_rewind_1).is_empty());
    // Rewound items remain in the log with `rewound_by == Some(rewind_1)`; kept items and the
    // `Rewind` marker itself remain un-rewound.
    assert_eq!(find_user(&after_rewind_1, "First").rewound_by, None);
    assert_eq!(find_assistant(&after_rewind_1, "Reply 1").rewound_by, None);
    assert_eq!(
        find_user(&after_rewind_1, "Second").rewound_by.as_ref(),
        Some(&rewind_1)
    );
    assert_eq!(
        find_assistant(&after_rewind_1, "Reply 2")
            .rewound_by
            .as_ref(),
        Some(&rewind_1)
    );
    let rewind_marker = after_rewind_1
        .iter()
        .find(|item| matches!(&item.kind, ItemKind::Rewind { rewind_id, .. } if *rewind_id == rewind_1))
        .unwrap();
    assert_eq!(rewind_marker.rewound_by, None);
    assert!(after_rewind_1.iter().any(|item| item.id == turn2_user.id));
    assert!(after_rewind_1.iter().any(|item| item.id == turn2_asst.id));

    // Send Turn 3: resumes the same session at Turn 1's assistant UUID with no Handoff digest.
    claude.script(&turns(&["Reply 3"]));
    thread.send("Third");
    thread.wait_for_turns(3);
    let launches = claude.launches();
    assert_eq!(launches.len(), 2, "{launches:#?}");
    assert_eq!(
        session_after(&launches[1].1, "--resume").as_deref(),
        Some(session_id.as_str())
    );
    assert_eq!(
        session_after(&launches[1].1, "--resume-session-at").as_deref(),
        Some(turn1_asst_uuid.as_str())
    );
    assert_eq!(claude.received().last().map(String::as_str), Some("Third"));

    // 2. Restart Steady and stop running holders so no process is running when rewinding again.
    let thread_id = thread.stop_with(steady);
    for socket in home.holder_sockets() {
        common::end_holder(&socket).expect("stop running holder");
    }
    home.wait_for_no_process();

    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id);
    thread.wait_until("reloaded log", |items| !items.is_empty());

    let launches_before = claude.launches().len();
    let rewind_2 = thread.rewind(turn1_user.id.clone());
    // Idle Claude rewind must not spawn a process eagerly.
    assert_eq!(claude.launches().len(), launches_before);
    assert!(home.holder_sockets().is_empty());

    let after_rewind_2 = thread.wait_until("rewind 2 patches applied", |items| {
        items.iter().any(|item| {
            matches!(&item.kind, ItemKind::UserMessage { text, .. } if text == "Third")
                && item.rewound_by.as_ref() == Some(&rewind_2)
        })
    });
    // Earlier rewound items keep their original `rewind_1`; newly rewound items get `rewind_2`.
    assert_eq!(
        find_user(&after_rewind_2, "Second").rewound_by.as_ref(),
        Some(&rewind_1)
    );
    assert_eq!(
        find_assistant(&after_rewind_2, "Reply 1")
            .rewound_by
            .as_ref(),
        Some(&rewind_2)
    );
    assert_eq!(
        find_user(&after_rewind_2, "Third").rewound_by.as_ref(),
        Some(&rewind_2)
    );

    // Forking at Turn 1's user message skips all rewound items; forking at a rewound item fails.
    assert!(matches!(
        thread.try_fork(turn2_asst.id.clone(), None),
        Outcome::Error(err) if err.code == ErrorCode::InvalidItem
    ));
    let forked = thread.fork(turn1_user.id.clone(), None);
    let fork_follower = Follower::follow(home.connect().0, forked.id);
    let fork_items = fork_follower.wait_until("fork after rewind", |items| !items.is_empty());
    assert!(
        fork_items.iter().all(|item| item.rewound_by.is_none()),
        "{fork_items:#?}"
    );
    assert!(
        !shape(&fork_items)
            .iter()
            .any(|s| s.contains("Second") || s.contains("Third"))
    );

    // Next Turn on the rewound Thread launches with `--resume-session-at <turn1_user_uuid>`.
    claude.script(&turns(&["Reply 4"]));
    thread.send("Fourth");
    thread.wait_for_turns(4);
    let launches = claude.launches();
    assert_eq!(launches.len(), launches_before + 1);
    assert_eq!(
        session_after(&launches.last().unwrap().1, "--resume").as_deref(),
        Some(session_id.as_str())
    );
    assert_eq!(
        session_after(&launches.last().unwrap().1, "--resume-session-at").as_deref(),
        Some(turn1_user_uuid.as_str())
    );
}

#[test]
fn pi_native_rewind_and_refusal_fallback_to_handoff() {
    let home = Home::new();
    let pi = FakePi::install(&home, &pi_scenario(&["R1", "R2", "R3"]));
    let _steady = home.start(options(&home));

    // 1. Native pi rewind in the live process: sends `/stead-rewind <entry>`, no Handoff.
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("pi")));
    thread.send("P1");
    thread.wait_for_turns(1);
    thread.send("P2");
    let items = thread.wait_for_turns(2);
    let turn1_asst = find_assistant(&items, "R1");
    let turn1_entry = turn1_asst.anchor.as_ref().unwrap().as_str().to_owned();

    let rewind_id = thread.rewind(turn1_asst.id.clone());
    wait_for("pi rewind command", || {
        pi.was_sent(&format!("/stead-rewind {turn1_entry}"))
            .then_some(())
    });
    thread.send("P3");
    let after = thread.wait_for_turns(3);
    assert_eq!(outcomes(&after), [TurnOutcome::Completed; 3]);
    assert!(handoffs(&after).is_empty());
    assert_eq!(
        find_user(&after, "P2").rewound_by.as_ref(),
        Some(&rewind_id)
    );
    assert_eq!(
        pi.launches().len(),
        1,
        "pi rewound in-place without restart"
    );
    assert_eq!(pi.prompts().last().map(String::as_str), Some("P3"));

    // 2. Runtime pi rewind refusal falls back to a Rewind Handoff of the kept log.
    let mut refusing = pi_scenario(&["A1", "A2"]);
    refusing.pi.rewind_error = Some("extension refused rewind".to_owned());
    refusing.state_file = Some(home.claude().with_file_name("fake-pi-refuse-state.json"));
    pi.script(&refusing);
    let thread2 = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("pi")));
    thread2.send("First kept");
    thread2.wait_for_turns(1);
    thread2.send("Second dropped");
    let items2 = thread2.wait_for_turns(2);
    let first_asst = find_assistant(&items2, "A1");

    // Next process (the Handoff fallback) will answer "A3". Send the prompt immediately behind
    // `rewind` (with a small rewind delay) to verify it waits for the Handoff session instead of
    // running on the un-rewound pi process.
    let mut next_proc = pi_scenario(&["A3"]);
    next_proc.state_file = Some(home.claude().with_file_name("fake-pi-after-refuse.json"));
    pi.script(&next_proc);
    thread2.rewind(first_asst.id.clone());
    thread2.send("Third via handoff");
    let after_handoff = thread2.wait_for_turns(3);
    let recorded = handoffs(&after_handoff);
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, Some(0));
    assert_eq!(recorded[0].1, 1);
    assert_eq!(recorded[0].2, HandoffReason::Rewind);
    assert!(recorded[0].3 > 0);
    assert_eq!(outcomes(&after_handoff), [TurnOutcome::Completed; 3]);
    let prompt = pi.prompts().pop().unwrap();
    assert!(prompt.starts_with("[Stead] "), "{prompt}");
    assert!(prompt.contains("First kept"), "{prompt}");
    assert!(prompt.contains("A1"), "{prompt}");
    assert!(!prompt.contains("Second dropped"), "{prompt}");
    assert!(!prompt.contains("A2"), "{prompt}");
    assert!(prompt.ends_with("Third via handoff"), "{prompt}");
}

#[test]
fn handoff_rewind_fallback_works_across_fresh_session() {
    let home = Home::new();
    home.configure(WORK_PROFILE);
    let claude = FakeClaude::install(&home, &turns(&["Reply before"]));
    let _steady = home.start(options(&home));

    let thread = Follower::of_a_new_thread(&home);
    thread.send("Before fresh");
    let after_first = thread.wait_for_turns(1);
    let before_asst = find_assistant(&after_first, "Reply before");

    assert!(matches!(thread.try_fresh_session(), Outcome::Result(_)));
    home.wait_for_no_process();

    claude.script(&turns(&["Reply after"]));
    thread.send("After fresh");
    thread.wait_for_turns(2);

    // Rewinding back to an item in session 0 (across the `FreshSession` in session 1) cannot
    // rewind session 1 natively, so Steady starts session 2 with a Rewind Handoff of session 0.
    let rewind_id = thread.rewind(before_asst.id.clone());
    home.wait_for_no_process();

    let after_rewind = thread.wait_until("handoff rewind recorded", |items| {
        !handoffs(items).is_empty()
    });
    let recorded = handoffs(&after_rewind);
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, Some(1));
    assert_eq!(recorded[0].1, 2);
    assert_eq!(recorded[0].2, HandoffReason::Rewind);
    assert!(recorded[0].3 > 0);

    // Both `FreshSession` and Turn 2 remain in the log, marked with `rewind_id`.
    let fresh = after_rewind
        .iter()
        .find(|item| matches!(item.kind, ItemKind::FreshSession))
        .unwrap();
    assert_eq!(fresh.rewound_by.as_ref(), Some(&rewind_id));
    assert_eq!(
        find_user(&after_rewind, "After fresh").rewound_by.as_ref(),
        Some(&rewind_id)
    );

    // Next prompt launches a fresh session with the digest of session 0 only.
    claude.script(&turns(&["After handoff reply"]));
    thread.send("Continue before fresh");
    thread.wait_for_turns(3);
    let launches = claude.launches();
    let launch_args = &launches.last().unwrap().1;
    assert!(
        !launch_args.contains("--resume-session-at"),
        "{launch_args}"
    );
    assert!(launch_args.contains("--session-id"), "{launch_args}");
    let prompt = claude.received().pop().unwrap();
    assert!(prompt.starts_with("[Stead] "), "{prompt}");
    assert!(prompt.contains("Before fresh"), "{prompt}");
    assert!(prompt.contains("Reply before"), "{prompt}");
    assert!(!prompt.contains("After fresh"), "{prompt}");
    assert!(!prompt.contains("Reply after"), "{prompt}");
    assert!(prompt.ends_with("Continue before fresh"), "{prompt}");

    // A later Handoff (profile switch to session 3) must still include session 0 alongside
    // session 2, rather than treating the rewound `FreshSession` in session 1 as a barrier.
    claude.script(&turns(&["Work reply"]));
    thread.set(on_profile("work"));
    home.wait_for_no_process();
    thread.send("On work profile");
    thread.wait_for_turns(4);
    let work_prompt = claude.received().pop().unwrap();
    assert!(work_prompt.starts_with("[Stead] "), "{work_prompt}");
    assert!(work_prompt.contains("Before fresh"), "{work_prompt}");
    assert!(work_prompt.contains("Reply before"), "{work_prompt}");
    assert!(
        work_prompt.contains("Continue before fresh"),
        "{work_prompt}"
    );
    assert!(work_prompt.contains("After handoff reply"), "{work_prompt}");
    assert!(!work_prompt.contains("After fresh"), "{work_prompt}");
    assert!(work_prompt.ends_with("On work profile"), "{work_prompt}");
}

#[test]
fn fork_and_rewind_refuse_invalid_targets_and_working_threads() {
    let home = Home::new();
    let release = home.claude().with_file_name("release");
    let held_turn = TurnSpec::new().with_action(Action::held_text_burst(
        2,
        "held",
        true,
        0,
        HoldSpec {
            before_chunk: 1,
            until_exists: release.clone(),
        },
    ));
    let scenario = Scenario::claude()
        .with_turn(says("First reply"))
        .with_turn(held_turn);
    FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));

    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    let items = thread.wait_for_turns(1);
    let first_asst = find_assistant(&items, "First reply");

    // Unknown Thread.
    let missing_fork = thread.client.request(RequestBody::ThreadFork {
        thread_id: ThreadId::new("missing"),
        item_id: first_asst.id.clone(),
        title: None,
    });
    assert!(matches!(
        outcome(&thread.client, missing_fork),
        Outcome::Error(err) if err.code == ErrorCode::UnknownThread
    ));
    let missing_rewind = thread.client.request(RequestBody::ThreadRewind {
        thread_id: ThreadId::new("missing"),
        target_item_id: first_asst.id.clone(),
        mode: RewindMode::ConversationOnly,
    });
    assert!(matches!(
        outcome(&thread.client, missing_rewind),
        Outcome::Error(err) if err.code == ErrorCode::UnknownThread
    ));

    // Unknown item and blank title.
    assert!(matches!(
        thread.try_fork(ItemId::new("no-such-item"), None),
        Outcome::Error(err) if err.code == ErrorCode::UnknownItem
    ));
    assert!(matches!(
        thread.try_fork(first_asst.id.clone(), Some("   ")),
        Outcome::Error(err) if err.code == ErrorCode::InvalidTitle
    ));
    assert!(matches!(
        thread.try_rewind(ItemId::new("no-such-item")),
        Outcome::Error(err) if err.code == ErrorCode::UnknownItem
    ));

    // While a Turn is running, `thread_rewind` is refused (`ThreadWorking`), while forking at the
    // earlier completed item still succeeds.
    thread.send("In flight");
    thread.wait_until("working", |items| {
        items
            .iter()
            .filter(|i| matches!(i.kind, ItemKind::TurnStarted { .. }))
            .count()
            == 2
    });
    assert!(matches!(
        thread.try_rewind(first_asst.id.clone()),
        Outcome::Error(err) if err.code == ErrorCode::ThreadWorking
    ));
    let forked_while_working = thread.fork(first_asst.id.clone(), None);
    assert_eq!(forked_while_working.state, ThreadState::Idle);

    fs::write(&release, "").unwrap();
    thread.wait_for_turns(2);

    // Rewinding to an already-rewound item is refused (`InvalidItem`).
    let second_asst = find_assistant(&thread.items(), "held0held1");
    thread.rewind(first_asst.id.clone());
    assert!(matches!(
        thread.try_rewind(second_asst.id.clone()),
        Outcome::Error(err) if err.code == ErrorCode::InvalidItem
    ));
}

#[test]
fn fork_inherits_all_parent_options_including_model_options() {
    let home = Home::new();
    let binary = home.claude().with_file_name("fake-harness");
    let model_opts = vec![
        ModelOptionSpec::switch("fast").in_category("speed"),
        ModelOptionSpec::switch("deep"),
        ModelOptionSpec::choice("style", &["plain", "true"]),
    ];
    let mut scenario = Scenario::claude()
        .with_model_options("", model_opts.clone())
        .with_turn(says("Parent reply"));
    scenario.initialize.current_permission_mode = "acceptEdits".to_owned();
    let fake = FakeClaude::install_at(&binary, &scenario);
    home.configure(&format!(
        "[profiles.fake]\nharness = \"fake\"\nbinary_path = \"{}\"\n",
        binary.display()
    ));
    let _steady = home.start(options(&home));

    let mut chosen = BTreeMap::new();
    chosen.insert("fast".to_owned(), Some(ModelOptionValue::Switch(true)));
    chosen.insert(
        "style".to_owned(),
        Some(ModelOptionValue::Choice("plain".to_owned())),
    );
    let parent = Follower::of_a_new_thread_with(
        home.connect().0,
        Some(ThreadOptions {
            profile: Some("fake".to_owned()),
            model: Some("fake-model-1".to_owned()),
            effort: Some("high".to_owned()),
            model_options: chosen,
            access_level: Some(AccessLevel::AutoAcceptEdits),
            plan_mode: Some(true),
        }),
    );
    parent.send("Hello parent");
    let items = parent.wait_for_turns(1);
    let parent_asst = find_assistant(&items, "Parent reply");

    let forked = parent.fork(parent_asst.id, Some("With options"));
    assert_eq!(forked.profile, "fake");
    assert_eq!(forked.model.as_deref(), Some("fake-model-1"));
    assert_eq!(forked.effort.as_deref(), Some("high"));
    assert_eq!(
        forked.model_options,
        BTreeMap::from([
            ("fast".to_owned(), ModelOptionValue::Switch(true)),
            (
                "style".to_owned(),
                ModelOptionValue::Choice("plain".to_owned())
            ),
        ])
    );
    assert_eq!(forked.access_level, AccessLevel::AutoAcceptEdits);
    assert!(forked.plan_mode);

    // Next Turn on the Fork launches with the inherited model options applied.
    let mut fork_scenario = Scenario::claude()
        .with_model_options("", model_opts)
        .with_turn(says("Fork reply"));
    fork_scenario.initialize.current_permission_mode = "acceptEdits".to_owned();
    fake.script(&fork_scenario);
    let fork = Follower::follow(home.connect().0, forked.id);
    fork.send("Hello fork");
    let fork_items = fork.wait_for_turns(2);
    assert_eq!(outcomes(&fork_items), [TurnOutcome::Completed; 2]);
    let received = fake.received();
    assert!(
        received
            .iter()
            .filter(|line| *line == "set_model_option fast=true")
            .count()
            >= 2,
        "Fork should send inherited model options to its Harness: {received:#?}"
    );
    assert!(
        received
            .iter()
            .filter(|line| *line == r#"set_model_option style="plain""#)
            .count()
            >= 2,
        "Fork should send inherited choice option to its Harness: {received:#?}"
    );
}

#[test]
fn rewind_followed_by_fresh_session_does_not_leak_rewind_command() {
    let home = Home::new();
    let pi = FakePi::install(&home, &pi_scenario(&["R1", "R2"]));
    let _steady = home.start(options(&home));

    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("pi")));
    thread.send("P1");
    thread.wait_for_turns(1);
    thread.send("P2");
    let items = thread.wait_for_turns(2);
    let turn1_asst = find_assistant(&items, "R1");

    // Rewind and immediately start a Fresh session before sending the next prompt; the queued
    // `RewindTo` command from session 0 must not leak into session 1 or trigger a spurious
    // `HandoffReason::Rewind` fallback.
    let mut fresh_proc = pi_scenario(&["R3"]);
    fresh_proc.state_file = Some(home.claude().with_file_name("fake-pi-fresh-state.json"));
    pi.script(&fresh_proc);
    thread.rewind(turn1_asst.id.clone());
    assert!(matches!(thread.try_fresh_session(), Outcome::Result(_)));
    home.wait_for_no_process();

    thread.send("P3 after fresh");
    let after = thread.wait_for_turns(3);
    assert_eq!(outcomes(&after), [TurnOutcome::Completed; 3]);
    assert!(
        handoffs(&after).is_empty(),
        "FreshSession after Rewind must not be clobbered by a Rewind Handoff: {:?}",
        handoffs(&after)
    );
    assert_eq!(
        pi.prompts().last().map(String::as_str),
        Some("P3 after fresh")
    );
}

#[test]
fn rewind_before_the_first_message_keeps_nothing_and_starts_a_new_session() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &turns(&["Reply 1", "Reply 2"]));
    let _steady = home.start(options(&home));

    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    thread.wait_for_turns(1);
    thread.send("Second");
    let items = thread.wait_for_turns(2);
    let first = find_user(&items, "First");
    let rewind_before = |item_id: &ItemId| {
        let request = thread.client.request(RequestBody::ThreadRewindBefore {
            thread_id: thread.thread_id.clone(),
            item_id: item_id.clone(),
            mode: RewindMode::ConversationOnly,
        });
        outcome(&thread.client, request)
    };

    // Only a message of the Thread can be rewound to before.
    assert!(matches!(
        rewind_before(&find_assistant(&items, "Reply 1").id),
        Outcome::Error(err) if err.code == ErrorCode::InvalidItem
    ));
    assert!(matches!(
        rewind_before(&ItemId::new("no-such-item")),
        Outcome::Error(err) if err.code == ErrorCode::UnknownItem
    ));

    let Outcome::Result(ResponseBody::ThreadRewound { rewind_id }) = rewind_before(&first.id)
    else {
        panic!("the Thread wasn't rewound");
    };
    // Every item goes, and each gets its patch after the marker.
    thread.wait_until("rewind patches applied", |items| {
        let is_marker = |item: &Item| matches!(item.kind, ItemKind::Rewind { .. });
        items.iter().any(is_marker)
            && items
                .iter()
                .all(|item| is_marker(item) || item.rewound_by.as_ref() == Some(&rewind_id))
    });
    assert!(matches!(
        rewind_before(&first.id),
        Outcome::Error(err) if err.code == ErrorCode::InvalidItem
    ));

    home.wait_for_no_process();
    claude.script(&turns(&["Reply 3"]));
    thread.send("First, again");
    let items = thread.wait_for_turns(3);
    let launches = claude.launches();
    assert_eq!(launches.len(), 2, "{launches:#?}");
    assert_eq!(
        session_after(&launches[1].1, "--resume"),
        None,
        "{launches:#?}"
    );
    assert!(handoffs(&items).is_empty(), "{:#?}", shape(&items));
    assert_eq!(find_user(&items, "First, again").session_index, 1);
    assert_eq!(
        claude.received().last().map(String::as_str),
        Some("First, again")
    );

    // All that is kept now is the marker of the Rewind, so there is still nothing to hand off.
    let again = find_user(&items, "First, again");
    let request = thread.client.request(RequestBody::ThreadRewindBefore {
        thread_id: thread.thread_id.clone(),
        item_id: again.id,
        mode: RewindMode::ConversationOnly,
    });
    assert!(matches!(
        outcome(&thread.client, request),
        Outcome::Result(ResponseBody::ThreadRewound { .. })
    ));
    home.wait_for_no_process();
    claude.script(&turns(&["Reply 4"]));
    thread.send("First, once more");
    let items = thread.wait_for_turns(4);
    assert!(handoffs(&items).is_empty(), "{:#?}", shape(&items));
}

/// The responses from here on report `tokens` in the context.
fn context(tokens: u64) -> Action {
    Action::TurnUsage(TurnUsageSpec {
        input_tokens: tokens,
        context_window: Some(200_000),
        ..TurnUsageSpec::default()
    })
}

/// Waits until the Thread's Environment index record gives `expected` as its context usage.
fn wait_for_context_usage(home: &Home, thread_id: &ThreadId, expected: &Value) {
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let found = || {
        while client.events().try_recv().is_ok() {}
        let (_, records) = client.environment_index(index)?;
        let record = records.get(THREAD_RECORD_KIND, thread_id.as_str())?;
        Some(record["context_usage"].clone())
    };
    wait_for_or(
        || (found()? == *expected).then_some(()),
        || format!("context usage {expected} never came, but {:?}", found()),
    );
}

#[test]
fn the_index_record_has_the_latest_context_usage_past_the_tail_window_and_through_a_rewind() {
    const TAIL: u32 = 200;
    let home = Home::new();
    // A response ends, and so reports its usage, when the tool that it calls has run.
    let run_tool = |turn: TurnSpec, id: &str| {
        turn.with_action(Action::tool_use(id, "Bash", json!({ "command": "true" })))
            .with_action(Action::tool_result(id, json!("ok"), false))
    };
    // So the first Turn's `context_usage` item comes before its reply, and a Rewind to that keeps it.
    let first = run_tool(TurnSpec::new().with_action(context(1_000)), "read")
        .with_action(Action::text(["Reply 1"]));
    let mut second = TurnSpec::new()
        .with_action(context(5_000))
        .with_action(Action::text(["Starting"]));
    for at in 0..TAIL {
        second = run_tool(second, &format!("tool-{at}"));
    }
    second = second
        .with_action(context(9_000))
        .with_action(Action::text(["Still going"]));
    let second = run_tool(second, "last").with_action(Action::wait_for_interrupt());
    let scenario = Scenario::claude().with_turn(first).with_turn(second);
    let _claude = FakeClaude::install(&home, &scenario);
    let steady = home.start(options(&home));

    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    let items = thread.wait_for_turns(1);
    let reply = find_assistant(&items, "Reply 1");
    let after_first = json!({ "used_tokens": 1_000, "window_tokens": 200_000 });
    wait_for_context_usage(&home, &thread.thread_id, &after_first);

    // The record follows the reports while the Turn runs, though the Turn's `context_usage` item
    // is older than what a View that opens now is sent.
    thread.send("Second");
    thread.wait_for_text("Still going");
    let latest = json!({ "used_tokens": 9_000, "window_tokens": 200_000 });
    wait_for_context_usage(&home, &thread.thread_id, &latest);
    assert_eq!(thread.state(), ThreadState::Working);
    let (view, _) = home.connect();
    let tail = view.subscribe_thread_log_tail(thread.thread_id.clone(), TAIL);
    let held = wait_for("the tail of the log", || {
        let (cursor, items) = view.thread_log(tail)?;
        cursor.map(|_| items)
    });
    assert!(
        !held
            .as_slice()
            .iter()
            .any(|item| matches!(item.kind, ItemKind::ContextUsage { .. })),
        "{:#?}",
        shape(held.as_slice())
    );
    thread.interrupt();
    thread.wait_for_turns(2);

    // A Fork has what the items that it copies say.
    let fork = thread.fork(reply.id.clone(), None);
    wait_for_context_usage(&home, &fork.id, &after_first);

    thread.rewind(reply.id);
    wait_for_context_usage(&home, &thread.thread_id, &after_first);

    let thread_id = thread.stop_with(steady);
    let _steady = home.start(options(&home));
    wait_for_context_usage(&home, &thread_id, &after_first);
}
