//! Handoffs: the digest that the next Harness session is given, as a pure function of Thread log
//! items, and what a Harness gets of it, through `stead-client` against a real Steady.

mod common;

use std::fs;
use std::sync::Arc;

use common::claude::{FakeClaude, Follower, outcomes, says, shape};
use common::pi::{FakePi, pi_scenario};
use common::{Home, wait_for};
use serde_json::json;
use stead_daemon::handoff::digest::{self, Digest};
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{PiExtensionCompaction, Scenario};
use stead_protocol::thread::ThreadOptions;
use stead_protocol::thread_log::{
    Attachment, HandoffReason, Item, ItemId, ItemKind, ItemStatus, MessageSender, Origin, RewindId,
    SubagentId, Todo, TodoStatus, ToolCallId, ToolKind, TurnOutcome,
};

/// Room for everything that these tests put in a digest.
const PLENTY: u64 = 10_000;

fn item(kind: ItemKind) -> Item {
    Item {
        id: ItemId::new("item"),
        turn_id: None,
        scope: None,
        session_index: 0,
        anchor: None,
        origin: Origin::Live,
        rewound_by: None,
        resolution: None,
        kind,
    }
}

fn user(text: &str) -> Item {
    item(ItemKind::UserMessage {
        text: text.to_owned(),
        attachments: Vec::new(),
        withdrawn: false,
        sender: None,
    })
}

fn assistant(text: &str) -> Item {
    item(ItemKind::AssistantMessage {
        text: text.to_owned(),
    })
}

fn call(title: &str, output: &str, status: ItemStatus) -> Item {
    item(ItemKind::ToolCall {
        call_id: ToolCallId::new("c"),
        tool_name: "Bash".to_owned(),
        tool_kind: ToolKind::Command,
        input: json!({ "command": "secret-input" }),
        title: title.to_owned(),
        output: output.to_owned(),
        status,
    })
}

fn todo(text: &str, status: TodoStatus) -> Todo {
    let text = text.to_owned();
    Todo { text, status }
}

fn build(items: &[Item], budget: u64) -> Digest {
    digest::build(items, budget).expect("there is something to tell")
}

#[test]
fn a_digest_tells_what_was_said_and_done_oldest_first() {
    let items = [
        user("Fix the parser"),
        item(ItemKind::Reasoning {
            text: "Hidden thoughts".to_owned(),
        }),
        assistant("On it.\nReading first."),
        call(
            "Run the\n  tests",
            "a very long output",
            ItemStatus::Completed,
        ),
        call("Bash", "", ItemStatus::Failed),
        item(ItemKind::Plan {
            text: "1. Read\n2. Fix".to_owned(),
        }),
        item(ItemKind::TodoList {
            todos: vec![
                todo("Read", TodoStatus::Completed),
                todo("Fix", TodoStatus::InProgress),
                todo("Test", TodoStatus::Pending),
            ],
        }),
        item(ItemKind::UserMessage {
            text: "Go on".to_owned(),
            attachments: Vec::new(),
            withdrawn: false,
            sender: Some(MessageSender::Stead {
                reasons: Vec::new(),
            }),
        }),
        item(ItemKind::UserMessage {
            text: "See this".to_owned(),
            attachments: vec![Attachment::Path {
                path: "/tmp/shot.png".to_owned(),
            }],
            withdrawn: false,
            sender: None,
        }),
    ];
    let expected = "\
[Stead] This conversation began in another agent session, which you can't see. This is what was said \
and done there, as background. Don't do again what is done.

User:
Fix the parser

Assistant:
On it.
Reading first.

Tool Bash: Run the tests (completed)

Tool Bash (failed)

Plan:
1. Read
2. Fix

Todo list:
- [x] Read
- [ ] Fix (in progress)
- [ ] Test

Stead:
Go on

User:
See this
Attached: /tmp/shot.png

[Stead] That was the earlier conversation. The next message follows.";
    let digest = build(&items, PLENTY);
    assert_eq!(digest.text, expected);
    // About 4 characters each, rounded up.
    assert_eq!(digest.tokens, 120);
}

#[test]
fn lines_that_a_harness_could_run_are_indented() {
    let items = [
        user("/compact\nthen $skill\n$skill\n  /indented already"),
        assistant("Try:\n/clear\n./run /now"),
        item(ItemKind::Plan {
            text: "$deploy".to_owned(),
        }),
        item(ItemKind::TodoList {
            todos: vec![todo("Two\n/lines", TodoStatus::Pending)],
        }),
    ];
    let text = build(&items, PLENTY).text;
    assert!(
        text.contains(
            "User:\n  /compact\nthen $skill\n  $skill\n  /indented already\n\n\
             Assistant:\nTry:\n  /clear\n./run /now\n\n\
             Plan:\n  $deploy\n\n\
             Todo list:\n- [ ] Two /lines\n\n"
        ),
        "{text}"
    );
    assert!(!text.lines().any(|line| line.starts_with(['/', '$'])));
}

#[test]
fn a_digest_leaves_out_what_the_agent_never_read_or_what_was_taken_back() {
    let mut rewound = assistant("Rewound");
    rewound.rewound_by = Some(RewindId::new("r"));
    let mut of_a_subagent = assistant("From a Subagent");
    of_a_subagent.scope = Some(SubagentId::new("s"));
    let withdrawn = item(ItemKind::UserMessage {
        text: "Withdrawn".to_owned(),
        attachments: Vec::new(),
        withdrawn: true,
        sender: None,
    });
    let empty = assistant(" \n");
    let left_out = [rewound, of_a_subagent, withdrawn, empty];
    assert_eq!(digest::build(&left_out, PLENTY), None);
    assert_eq!(digest::build(&[], PLENTY), None);

    let mut items = left_out.to_vec();
    items.push(user("Kept"));
    let text = build(&items, PLENTY).text;
    assert!(text.contains("\n\nUser:\nKept\n\n"), "{text}");
    for gone in ["Rewound", "Subagent", "Withdrawn", "Assistant:"] {
        assert!(!text.contains(gone), "{gone} in {text}");
    }
    assert!(!text.contains("left out"), "nothing was cut: {text}");
}

#[test]
fn a_digest_that_does_not_fit_keeps_the_newest_items_and_says_so() {
    let mut items: Vec<Item> = (1..=50)
        .map(|n| user(&format!("Message {n} {}", "x".repeat(100))))
        .collect();
    items.push(assistant("The newest"));
    for budget in [150, 200, 500] {
        let digest = build(&items, budget);
        assert!(digest.tokens <= budget, "{} > {budget}", digest.tokens);
        let text = digest.text;
        assert_eq!(
            u64::try_from(text.chars().count().div_ceil(4)),
            Ok(digest.tokens)
        );
        assert!(
            text.contains("\n\nEarlier history was left out.\n\nUser:\nMessage "),
            "{text}"
        );
        assert!(
            text.contains("\n\nMessage 50 ") || text.contains("User:\nMessage 50 "),
            "{text}"
        );
        assert!(text.contains("Assistant:\nThe newest\n\n"), "{text}");
        assert!(!text.contains("Message 1 "), "{text}");
        // Each that is there is there in full.
        for message in text.split("Message ").skip(1) {
            assert!(message.contains(&"x".repeat(100)), "{text}");
        }
    }
}

#[test]
fn a_newest_message_too_long_for_the_budget_is_cut() {
    let items = [
        user("Old"),
        // Not ASCII, so that counting bytes would cut it elsewhere.
        user(&"é".repeat(10_000)),
        call("Run it", "", ItemStatus::Completed),
    ];
    let digest = build(&items, 200);
    assert!((195..=200).contains(&digest.tokens), "{}", digest.tokens);
    let text = digest.text;
    assert!(
        text.contains("Earlier history was left out.\n\nUser:\né"),
        "{text}"
    );
    assert!(
        text.contains("é… (cut short)\n\nTool Bash: Run it (completed)"),
        "{text}"
    );
    assert!(!text.contains("Old"), "{text}");
}

/// A profile with another Continuation key than `claude`'s, and one of the same key.
const PROFILES: &str = r#"
    [profiles.work]
    harness = "claude"
    home = "~/.claude-work"

    [profiles.work-two]
    harness = "claude"
    home = "~/.claude-work"

    [profiles.broken]
    harness = "claude"
    home = "~/.claude-work"
    env.TOKEN = { secret = "missing" }
"#;

fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

fn on_profile(slug: &str) -> ThreadOptions {
    ThreadOptions {
        profile: Some(slug.to_owned()),
        ..ThreadOptions::default()
    }
}

/// Turns that say these texts.
fn turns(texts: &[&str]) -> Scenario {
    let texts = texts.iter();
    texts.fold(Scenario::claude(), |scenario, text| {
        scenario.with_turn(says(text))
    })
}

fn wait_for_no_process(home: &Home) {
    wait_for("the end of the process", || {
        home.holder_sockets().is_empty().then_some(())
    });
}

/// The sessions, the reason and the tokens of each Handoff in the log.
fn handoffs(items: &[Item]) -> Vec<(Option<u32>, u32, HandoffReason, u64)> {
    let handoffs = items.iter().filter_map(|item| match item.kind {
        ItemKind::Handoff {
            from_session_index,
            to_session_index,
            reason,
            digest_tokens,
        } => {
            assert_eq!(item.session_index, to_session_index);
            Some((from_session_index, to_session_index, reason, digest_tokens))
        }
        _ => None,
    });
    handoffs.collect()
}

/// The digest in a prompt that a Harness was sent in front of `message`, with about how many tokens
/// it has.
fn digest_before(prompt: &str, message: &str) -> (String, u64) {
    let digest = prompt.strip_suffix(message).unwrap().trim_end();
    assert!(digest.starts_with("[Stead] "), "{prompt}");
    let tokens = digest.chars().count().div_ceil(4);
    (digest.to_owned(), tokens.try_into().unwrap())
}

#[test]
fn a_switch_to_another_continuation_key_gives_the_new_session_a_digest_once() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &turns(&["Parser fixed"]));
    home.configure(PROFILES);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Fix the parser\n/compact");
    thread.wait_for_turns(1);

    claude.script(&turns(&["Tests added", "Done"]));
    thread.set(on_profile("work"));
    wait_for_no_process(&home);
    thread.send("Add tests");
    thread.wait_for_turns(2);
    thread.send("Anything else?");
    let items = thread.wait_for_turns(3);
    assert_eq!(outcomes(&items), [TurnOutcome::Completed; 3]);
    assert_eq!(
        shape(&items)[5..9],
        [
            "profile: claude to work (Handoff)",
            "handoff: ProfileSwitch Some(0) to 1",
            "user: Add tests",
            "started",
        ]
    );

    let received = claude.received();
    let (digest, tokens) = digest_before(&received[3], "Add tests");
    assert!(
        digest.contains("User:\nFix the parser\n  /compact\n\nAssistant:\nParser fixed\n\n"),
        "{digest}"
    );
    assert!(!digest.contains("Add tests"), "{digest}");
    assert_eq!(
        handoffs(&items),
        [(Some(0), 1, HandoffReason::ProfileSwitch, tokens)]
    );
    assert_eq!(received[4..], ["Anything else?"]);
}

#[test]
fn a_digest_goes_out_again_when_the_first_launch_of_its_session_fails() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &turns(&["One"]));
    home.configure(PROFILES);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    thread.wait_for_turns(1);
    thread.set(on_profile("broken"));
    wait_for_no_process(&home);
    thread.send("Second");
    assert_eq!(
        outcomes(&thread.wait_for_turns(2)),
        [TurnOutcome::Completed, TurnOutcome::Failed]
    );

    // The switch keeps the session, whose Harness still knows nothing.
    claude.script(&turns(&["Three"]));
    thread.set(on_profile("work-two"));
    thread.send("Third");
    let items = thread.wait_for_turns(3);
    assert_eq!(handoffs(&items).len(), 1);
    let (digest, _) = digest_before(claude.received().last().unwrap(), "Third");
    assert!(
        digest.contains("User:\nFirst\n\nAssistant:\nOne\n\nUser:\nSecond\n\n"),
        "{digest}"
    );
}

#[test]
fn a_digest_has_nothing_from_before_a_fresh_session() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &turns(&["One"]));
    home.configure(PROFILES);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    thread.wait_for_turns(1);
    thread.try_fresh_session();
    wait_for_no_process(&home);
    claude.script(&turns(&["Two"]));
    thread.send("Second");
    thread.wait_for_turns(2);
    // The agent that forgot the first message had none of it to hand off.
    assert_eq!(claude.received().last().unwrap(), "Second");

    claude.script(&turns(&["Three"]));
    thread.set(on_profile("work"));
    wait_for_no_process(&home);
    thread.send("Third");
    thread.wait_for_turns(3);
    let (digest, _) = digest_before(claude.received().last().unwrap(), "Third");
    assert!(
        digest.contains("Second") && digest.contains("Two"),
        "{digest}"
    );
    assert!(
        !digest.contains("First") && !digest.contains("One"),
        "{digest}"
    );
}

#[test]
fn a_digest_reaches_another_harness() {
    let home = Home::new();
    FakeClaude::install(&home, &turns(&["From Claude"]));
    let pi = FakePi::install(&home, &pi_scenario(&["From pi", "Again"]));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    thread.wait_for_turns(1);
    thread.set(on_profile("pi"));
    wait_for_no_process(&home);
    thread.send("Second");
    thread.wait_for_turns(2);
    thread.send("Third");
    thread.wait_for_turns(3);
    let prompts = pi.prompts();
    let (digest, _) = digest_before(&prompts[0], "Second");
    assert!(digest.contains("Assistant:\nFrom Claude\n\n"), "{digest}");
    assert_eq!(prompts[1..], ["Third"]);
}

#[test]
fn a_prompt_that_pi_refuses_has_the_digest_once_when_it_is_sent_again() {
    let home = Home::new();
    FakeClaude::install(&home, &turns(&["From Claude"]));
    let compacted = home.claude().with_file_name("compacted");
    let mut scenario = pi_scenario(&["From pi"]);
    scenario.pi.extension_compaction = Some(PiExtensionCompaction {
        after_turns: 0,
        until_exists: compacted.clone(),
    });
    let pi = FakePi::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    thread.wait_for_turns(1);
    thread.set(on_profile("pi"));
    thread.send("Second");
    wait_for("the refused prompt", || pi.was_sent("Second").then_some(()));
    fs::write(&compacted, "").unwrap();
    thread.wait_for_turns(2);
    let prompts = pi.prompts();
    assert!(prompts.len() > 1, "{prompts:?}");
    for prompt in prompts {
        let (digest, _) = digest_before(&prompt, "Second");
        assert_eq!(digest.matches("From Claude").count(), 1, "{digest}");
    }
}
