//! End-to-end tests for Stead's fixed instructions across every Harness channel (Claude, pi, agy,
//! ACP native `systemPrompt`, and ACP prompt-borne `<stead_instructions>`), plus `harness_list`,
//! non-headless launch exclusion, and hiding from the Thread log, search, titles, and Handoff
//! digests.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::claude::{Follower, on_profile, read_complete_stdin_log, says};
use common::diagnostics::WaitForNoProcess;
use common::{Home, outcome, wait_for, write_script};
use serde_json::{Value, json};
use stead_daemon::database::harness_sessions::{self, PromptInstructions};
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{
    Action, LaunchLogEntry, OneShotSpec, Scenario, StdinLogEntry, TurnSpec, read_launch_log,
};
use stead_harness::instructions;
use stead_protocol::request::{Outcome, RequestBody, ResponseBody, RewindMode};
use stead_protocol::thread::ThreadOptions;
use stead_protocol::thread_log::{Item, ItemKind};

fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

fn fake_binary() -> PathBuf {
    let steady = Path::new(env!("CARGO_BIN_EXE_steady"));
    let binary = steady.with_file_name("stead-fake-harness");
    assert!(
        binary.is_file(),
        "`stead-fake-harness` is not built; run with \
         `mise run test -- -p stead-daemon --test instructions`"
    );
    binary
}

/// Installs `stead-fake-harness` at `home.root().join(name)` with a structured JSONL launch log
/// and stdin log. When `forward_args` is `false` (for ACP/agy wrappers whose CLI subcommands such
/// as `agy acp --process-per-session` are not parsed by `stead-fake-harness`), only `--version` is
/// forwarded; all JSON-RPC traffic still lands in `stdin.jsonl`.
struct FakeHarness {
    dir: PathBuf,
    path: PathBuf,
}

impl FakeHarness {
    fn install(home: &Home, name: &str, scenario: &Scenario, forward_args: bool) -> Self {
        let dir = home.root().join(format!("fake-{name}"));
        fs::create_dir_all(&dir).unwrap();
        let path = home.root().join(name);
        let binary = fake_binary();
        let script = if forward_args {
            format!(
                r#"exec "{binary}" --scenario "{dir}/scenario.json" --stdin-log "{dir}/stdin.jsonl" --launch-log "{dir}/launches.jsonl" "$@""#,
                binary = binary.display(),
                dir = dir.display(),
            )
        } else {
            format!(
                r#"for arg in "$@"; do
    if [ "$arg" = "--version" ]; then
        exec "{binary}" --scenario "{dir}/scenario.json" --launch-log "{dir}/launches.jsonl" --version
    fi
done
exec "{binary}" --scenario "{dir}/scenario.json" --stdin-log "{dir}/stdin.jsonl" --launch-log "{dir}/launches.jsonl""#,
                binary = binary.display(),
                dir = dir.display(),
            )
        };
        write_script(&path, &script);
        let harness = Self { dir, path };
        harness.script(scenario);
        harness
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn script(&self, scenario: &Scenario) {
        scenario
            .write_to_file(&self.dir.join("scenario.json"))
            .unwrap();
    }

    fn launches(&self) -> Vec<LaunchLogEntry> {
        let path = self.dir.join("launches.jsonl");
        if !path.exists() {
            return Vec::new();
        }
        read_launch_log(&path).unwrap()
    }

    fn wait_for_launches(&self, count: usize) -> Vec<LaunchLogEntry> {
        wait_for("recorded launches", || {
            let entries = self.launches();
            (entries.len() >= count).then_some(entries)
        })
    }

    fn stdin_entries(&self) -> Vec<StdinLogEntry> {
        read_complete_stdin_log(&self.dir.join("stdin.jsonl")).unwrap()
    }

    fn rpc_methods(&self, method: &str) -> Vec<Value> {
        self.stdin_entries()
            .into_iter()
            .filter(|entry| entry.control_subtype.as_deref() == Some(method))
            .map(|entry| entry.raw)
            .collect()
    }
}

fn prompt_blocks(entry: &Value) -> Vec<&str> {
    entry
        .pointer("/params/prompt")
        .and_then(Value::as_array)
        .expect("ACP params.prompt array")
        .iter()
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect()
}

fn assert_items_hide_instructions(items: &[Item]) {
    let stead_text = instructions::build();
    for item in items {
        let json = serde_json::to_string(item).unwrap();
        assert!(
            !json.contains(instructions::PROMPT_OPEN_TAG)
                && !json.contains(instructions::PROMPT_CLOSE_TAG)
                && !json.contains(&stead_text)
                && !json.contains("You are running in Stead"),
            "instructions leaked into Thread log item: {json}"
        );
    }
}

#[test]
fn claude_merges_profile_append_system_prompt_and_tracks_fingerprint_across_resume_and_compaction()
{
    let home = Home::new();
    let one_turn = |reply: &str| {
        let mut scenario = Scenario::claude().with_turn(says(reply));
        scenario.exit_after_turns = true;
        scenario
    };
    let claude = FakeHarness::install(&home, "claude", &one_turn("Turn 1"), true);
    let claude_path = claude.path().display().to_string();

    home.configure(&format!(
        r#"
        [profiles.claude]
        harness = "claude"
        binary_path = "{claude_path}"
        args = ["--append-system-prompt", "Profile custom prompt", "--append-system-prompt-file", "/tmp/extra.txt"]
        "#,
    ));

    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    let expected_merged = format!("Profile custom prompt\n\n{}", instructions::build());

    // Turn 1: New session merges profile's --append-system-prompt with Stead's, keeps
    // --append-system-prompt-file, and does not pass --system-prompt-snapshot.
    thread.send("First");
    thread.wait_for_turns(1);
    home.wait_for_no_process();

    // Turn 2: Resume with unchanged settings keeps merged prompt and omits snapshot-off flag.
    claude.script(&one_turn("Turn 2"));
    thread.send("Second");
    thread.wait_for_turns(2);
    home.wait_for_no_process();

    // Turn 3: Turning instructions.stead off counts as a text change -> drops Stead's text and
    // adds --system-prompt-snapshot off.
    home.configure(&format!(
        r#"
        [profiles.claude]
        harness = "claude"
        binary_path = "{claude_path}"
        args = ["--append-system-prompt", "Profile custom prompt", "--append-system-prompt-file", "/tmp/extra.txt"]
        instructions.stead = false
        "#,
    ));
    // Wait until Steady reloads steady.toml and stops returning Stead's instructions in harness_list.
    wait_for("profile reload with instructions.stead = false", || {
        let req = thread.client.request(RequestBody::HarnessList);
        let Outcome::Result(ResponseBody::HarnessList { harnesses }) = outcome(&thread.client, req)
        else {
            return None;
        };
        let profile = harnesses
            .iter()
            .find(|h| h.id == "claude")?
            .profiles
            .iter()
            .find(|p| p.slug == "claude")?;
        profile.instructions.is_none().then_some(())
    });

    claude.script(&one_turn("Turn 3"));
    thread.send("Third");
    thread.wait_for_turns(3);
    home.wait_for_no_process();

    // Turn 4: Resume again BEFORE compaction still carries --system-prompt-snapshot off, then
    // emits compact_boundary so the session fingerprint updates to the running process's text.
    let mut compact_turn = Scenario::claude().with_turn(
        TurnSpec::new()
            .with_action(Action::compact())
            .with_action(Action::text(["Turn 4 compacted"])),
    );
    compact_turn.exit_after_turns = true;
    claude.script(&compact_turn);
    thread.send("Fourth");
    thread.wait_for_turns(4);
    home.wait_for_no_process();

    // Turn 5: Resume AFTER compaction drops --system-prompt-snapshot off.
    claude.script(&one_turn("Turn 5"));
    thread.send("Fifth");
    thread.wait_for_turns(5);
    home.wait_for_no_process();

    let launches: Vec<_> = claude
        .launches()
        .into_iter()
        .filter(|entry| !entry.args.iter().any(|arg| arg == "--version"))
        .collect();
    assert_eq!(launches.len(), 5, "{launches:#?}");

    assert_eq!(
        launches[0].append_system_prompt,
        vec![expected_merged.clone()]
    );
    assert_eq!(
        launches[0].append_system_prompt_files,
        vec!["/tmp/extra.txt"]
    );
    assert_eq!(launches[0].system_prompt_snapshot, None);

    assert_eq!(launches[1].append_system_prompt, vec![expected_merged]);
    assert_eq!(
        launches[1].append_system_prompt_files,
        vec!["/tmp/extra.txt"]
    );
    assert_eq!(launches[1].system_prompt_snapshot, None);

    assert_eq!(
        launches[2].append_system_prompt,
        vec!["Profile custom prompt"]
    );
    assert_eq!(
        launches[2].append_system_prompt_files,
        vec!["/tmp/extra.txt"]
    );
    assert_eq!(launches[2].system_prompt_snapshot.as_deref(), Some("off"));

    assert_eq!(
        launches[3].append_system_prompt,
        vec!["Profile custom prompt"]
    );
    assert_eq!(launches[3].system_prompt_snapshot.as_deref(), Some("off"));

    assert_eq!(
        launches[4].append_system_prompt,
        vec!["Profile custom prompt"]
    );
    assert_eq!(launches[4].system_prompt_snapshot, None);
}

#[test]
fn claude_fork_inherits_parent_fingerprint_and_updates_on_compaction() {
    let home = Home::new();
    let one_turn = |reply: &str| {
        let mut scenario = Scenario::claude().with_turn(says(reply));
        scenario.exit_after_turns = true;
        scenario
    };
    let claude = FakeHarness::install(&home, "claude", &one_turn("Parent 1"), true);
    let claude_path = claude.path().display().to_string();

    let _steady = home.start(options(&home));
    let parent = Follower::of_a_new_thread(&home);
    parent.send("Parent turn");
    let parent_items = parent.wait_for_turns(1);
    home.wait_for_no_process();
    let assistant_id = parent_items
        .iter()
        .find(|item| matches!(item.kind, ItemKind::AssistantMessage { .. }))
        .unwrap()
        .id
        .clone();

    // Fork A: inherits parent's fingerprint with unchanged settings -> omits snapshot-off flag.
    claude.script(&one_turn("Fork A 1"));
    let fork_a = parent.fork(assistant_id.clone(), Some("Fork A"));
    let fork_a_follower = Follower::follow(home.connect().0, fork_a.id);
    fork_a_follower.send("Fork A prompt");
    fork_a_follower.wait_for_turns(2);
    home.wait_for_no_process();

    // Disable Stead's instructions before launching Fork B.
    home.configure(&format!(
        r#"
        [profiles.claude]
        harness = "claude"
        binary_path = "{claude_path}"
        instructions.stead = false
        "#,
    ));
    wait_for("profile reload with instructions.stead = false", || {
        let req = parent.client.request(RequestBody::HarnessList);
        let Outcome::Result(ResponseBody::HarnessList { harnesses }) = outcome(&parent.client, req)
        else {
            return None;
        };
        let profile = harnesses
            .iter()
            .find(|h| h.id == "claude")?
            .profiles
            .iter()
            .find(|p| p.slug == "claude")?;
        profile.instructions.is_none().then_some(())
    });

    // Fork B: inherits parent's fingerprint (which had Stead's text), so launching with
    // instructions.stead = false passes --system-prompt-snapshot off; compaction then updates the
    // fork's fingerprint so Turn 2 drops the flag.
    let mut compact_fork = Scenario::claude().with_turn(
        TurnSpec::new()
            .with_action(Action::compact())
            .with_action(Action::text(["Fork B 1 compacted"])),
    );
    compact_fork.exit_after_turns = true;
    claude.script(&compact_fork);
    let fork_b = parent.fork(assistant_id, Some("Fork B"));
    let fork_b_follower = Follower::follow(home.connect().0, fork_b.id);
    fork_b_follower.send("Fork B turn 1");
    fork_b_follower.wait_for_turns(2);
    home.wait_for_no_process();

    claude.script(&one_turn("Fork B 2"));
    fork_b_follower.send("Fork B turn 2");
    fork_b_follower.wait_for_turns(3);
    home.wait_for_no_process();

    let launches: Vec<_> = claude
        .launches()
        .into_iter()
        .filter(|entry| !entry.args.iter().any(|arg| arg == "--version"))
        .collect();
    assert_eq!(launches.len(), 4, "{launches:#?}");

    // Launch 0: Parent New.
    assert_eq!(
        launches[0].append_system_prompt,
        vec![instructions::build()]
    );
    assert_eq!(launches[0].system_prompt_snapshot, None);

    // Launch 1: Fork A (unchanged text).
    assert!(launches[1].args.iter().any(|arg| arg == "--fork-session"));
    assert_eq!(
        launches[1].append_system_prompt,
        vec![instructions::build()]
    );
    assert_eq!(launches[1].system_prompt_snapshot, None);

    // Launch 2: Fork B (setting turned off -> snapshot off).
    assert!(launches[2].args.iter().any(|arg| arg == "--fork-session"));
    assert!(launches[2].append_system_prompt.is_empty());
    assert_eq!(launches[2].system_prompt_snapshot.as_deref(), Some("off"));

    // Launch 3: Fork B resume after compaction -> snapshot flag dropped.
    assert!(launches[3].append_system_prompt.is_empty());
    assert_eq!(launches[3].system_prompt_snapshot, None);
}

#[test]
fn claude_rewind_before_compaction_invalidates_fingerprint_while_after_preserves_it() {
    let home = Home::new();
    let one_turn = |reply: &str| {
        let mut scenario = Scenario::claude().with_turn(says(reply));
        scenario.exit_after_turns = true;
        scenario
    };
    let claude = FakeHarness::install(&home, "claude", &one_turn("Turn 1"), true);
    let claude_path = claude.path().display().to_string();

    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);

    // Turn 1: New session with Stead's instructions on -> snapshotted fp_on.
    thread.send("First");
    let after_1 = thread.wait_for_turns(1);
    home.wait_for_no_process();
    let turn1_assistant = after_1
        .iter()
        .rev()
        .find(|item| matches!(item.kind, ItemKind::AssistantMessage { .. }))
        .unwrap()
        .id
        .clone();

    // Disable Stead's instructions -> fp_off.
    home.configure(&format!(
        r#"
        [profiles.claude]
        harness = "claude"
        binary_path = "{claude_path}"
        instructions.stead = false
        "#,
    ));
    wait_for("profile reload with instructions.stead = false", || {
        let req = thread.client.request(RequestBody::HarnessList);
        let Outcome::Result(ResponseBody::HarnessList { harnesses }) = outcome(&thread.client, req)
        else {
            return None;
        };
        let profile = harnesses
            .iter()
            .find(|h| h.id == "claude")?
            .profiles
            .iter()
            .find(|p| p.slug == "claude")?;
        profile.instructions.is_none().then_some(())
    });

    // Turn 2: Resumes with `--system-prompt-snapshot off` and compacts, promoting fp_off and
    // recording `instructions_compacted_at_seq`.
    let mut compact_turn = Scenario::claude().with_turn(
        TurnSpec::new()
            .with_action(Action::compact())
            .with_action(Action::text(["Turn 2 compacted"])),
    );
    compact_turn.exit_after_turns = true;
    claude.script(&compact_turn);
    thread.send("Second");
    let after_2 = thread.wait_for_turns(2);
    home.wait_for_no_process();
    let turn2_assistant = after_2
        .iter()
        .rev()
        .find(|item| matches!(item.kind, ItemKind::AssistantMessage { .. }))
        .unwrap()
        .id
        .clone();

    // Turn 3: Resumes after compaction -> drops `--system-prompt-snapshot off`.
    claude.script(&one_turn("Turn 3"));
    thread.send("Third");
    thread.wait_for_turns(3);
    home.wait_for_no_process();

    // Rewind to AFTER Turn 2's assistant message (post-compaction) -> keeps fp_off and still omits
    // `--system-prompt-snapshot off`.
    let req = thread.client.request(RequestBody::ThreadRewind {
        thread_id: thread.thread_id.clone(),
        target_item_id: turn2_assistant,
        mode: RewindMode::ConversationOnly,
    });
    assert!(matches!(
        outcome(&thread.client, req),
        Outcome::Result(ResponseBody::ThreadRewound { .. })
    ));
    claude.script(&one_turn("Turn 4"));
    thread.send("Fourth");
    thread.wait_for_turns(4);
    home.wait_for_no_process();

    // Rewind to AFTER Turn 1's assistant message (pre-compaction) -> cuts before compact_boundary
    // so fp_off must be invalidated and the next launch MUST pass `--system-prompt-snapshot off`.
    let req = thread.client.request(RequestBody::ThreadRewind {
        thread_id: thread.thread_id.clone(),
        target_item_id: turn1_assistant,
        mode: RewindMode::ConversationOnly,
    });
    assert!(matches!(
        outcome(&thread.client, req),
        Outcome::Result(ResponseBody::ThreadRewound { .. })
    ));
    claude.script(&one_turn("Turn 5"));
    thread.send("Fifth");
    thread.wait_for_turns(5);
    home.wait_for_no_process();

    let launches: Vec<_> = claude
        .launches()
        .into_iter()
        .filter(|entry| !entry.args.iter().any(|arg| arg == "--version"))
        .collect();
    assert_eq!(launches.len(), 5, "{launches:#?}");

    assert_eq!(launches[0].system_prompt_snapshot, None);
    assert_eq!(launches[1].system_prompt_snapshot.as_deref(), Some("off"));
    assert_eq!(launches[2].system_prompt_snapshot, None);
    // Launch 3 (after post-compaction rewind): keeps fp_off -> omits snapshot off.
    assert!(
        launches[3]
            .args
            .iter()
            .any(|arg| arg == "--resume-session-at")
    );
    assert_eq!(launches[3].system_prompt_snapshot, None);
    // Launch 4 (after pre-compaction rewind): fp_off invalidated -> passes snapshot off.
    assert!(
        launches[4]
            .args
            .iter()
            .any(|arg| arg == "--resume-session-at")
    );
    assert_eq!(launches[4].system_prompt_snapshot.as_deref(), Some("off"));
}

#[test]
fn claude_fork_before_compaction_invalidates_fingerprint_and_after_preserves_remapped_seq() {
    let home = Home::new();
    let one_turn = |reply: &str| {
        let mut scenario = Scenario::claude().with_turn(says(reply));
        scenario.exit_after_turns = true;
        scenario
    };
    let claude = FakeHarness::install(&home, "claude", &one_turn("Parent 1"), true);
    let claude_path = claude.path().display().to_string();

    let _steady = home.start(options(&home));
    let parent = Follower::of_a_new_thread(&home);

    // Parent Turn 1: instructions.stead = true -> snapshotted fp_on.
    parent.send("Parent 1");
    let after_1 = parent.wait_for_turns(1);
    home.wait_for_no_process();
    let turn1_assistant = after_1
        .iter()
        .rev()
        .find(|item| matches!(item.kind, ItemKind::AssistantMessage { .. }))
        .unwrap()
        .id
        .clone();

    // Turn instructions.stead off -> fp_off.
    home.configure(&format!(
        r#"
        [profiles.claude]
        harness = "claude"
        binary_path = "{claude_path}"
        instructions.stead = false
        "#,
    ));
    wait_for("profile reload with instructions.stead = false", || {
        let req = parent.client.request(RequestBody::HarnessList);
        let Outcome::Result(ResponseBody::HarnessList { harnesses }) = outcome(&parent.client, req)
        else {
            return None;
        };
        let profile = harnesses
            .iter()
            .find(|h| h.id == "claude")?
            .profiles
            .iter()
            .find(|p| p.slug == "claude")?;
        profile.instructions.is_none().then_some(())
    });

    // Parent Turn 2: compacts with fp_off -> updates parent fingerprint & compaction seq.
    let mut compact_turn = Scenario::claude().with_turn(
        TurnSpec::new()
            .with_action(Action::compact())
            .with_action(Action::text(["Parent 2 compacted"])),
    );
    compact_turn.exit_after_turns = true;
    claude.script(&compact_turn);
    parent.send("Parent 2");
    let after_2 = parent.wait_for_turns(2);
    home.wait_for_no_process();
    let turn2_assistant = after_2
        .iter()
        .rev()
        .find(|item| matches!(item.kind, ItemKind::AssistantMessage { .. }))
        .unwrap()
        .id
        .clone();

    // Fork A at Turn 1 (BEFORE compaction): must NOT inherit fp_off, so Fork A passes
    // `--system-prompt-snapshot off`.
    claude.script(&one_turn("Fork A reply"));
    let fork_a = parent.fork(turn1_assistant, Some("Fork before compaction"));
    let fork_a_follower = Follower::follow(home.connect().0, fork_a.id);
    fork_a_follower.send("Fork A prompt");
    fork_a_follower.wait_for_turns(2);
    home.wait_for_no_process();

    // Fork B at Turn 2 (AFTER compaction): inherits fp_off -> omits `--system-prompt-snapshot off`.
    claude.script(&one_turn("Fork B reply"));
    let fork_b = parent.fork(turn2_assistant, Some("Fork after compaction"));
    let fork_b_follower = Follower::follow(home.connect().0, fork_b.id);
    fork_b_follower.send("Fork B prompt");
    let fork_b_items = fork_b_follower.wait_for_turns(3);
    home.wait_for_no_process();

    // Rewind Fork B back to its copied Turn 1 assistant message (before the remapped compaction
    // seq) -> Fork B's next launch MUST pass `--system-prompt-snapshot off`.
    let fork_b_turn1_assistant = fork_b_items
        .iter()
        .find(|item| matches!(item.kind, ItemKind::AssistantMessage { .. }))
        .unwrap()
        .id
        .clone();
    let req = fork_b_follower.client.request(RequestBody::ThreadRewind {
        thread_id: fork_b_follower.thread_id.clone(),
        target_item_id: fork_b_turn1_assistant,
        mode: RewindMode::ConversationOnly,
    });
    assert!(matches!(
        outcome(&fork_b_follower.client, req),
        Outcome::Result(ResponseBody::ThreadRewound { .. })
    ));
    claude.script(&one_turn("Fork B after rewind"));
    fork_b_follower.send("Fork B rewound prompt");
    fork_b_follower.wait_for_turns(4);
    home.wait_for_no_process();

    let launches: Vec<_> = claude
        .launches()
        .into_iter()
        .filter(|entry| !entry.args.iter().any(|arg| arg == "--version"))
        .collect();
    assert_eq!(launches.len(), 5, "{launches:#?}");

    // Launch 0: Parent Turn 1 (New, fp_on).
    assert_eq!(launches[0].system_prompt_snapshot, None);
    // Launch 1: Parent Turn 2 (fp_off, compacts).
    assert_eq!(launches[1].system_prompt_snapshot.as_deref(), Some("off"));
    // Launch 2: Fork A (pre-compaction) -> must pass `--system-prompt-snapshot off`.
    assert!(launches[2].args.iter().any(|arg| arg == "--fork-session"));
    assert_eq!(launches[2].system_prompt_snapshot.as_deref(), Some("off"));
    // Launch 3: Fork B (post-compaction) -> inherits fp_off, omits snapshot off.
    assert!(launches[3].args.iter().any(|arg| arg == "--fork-session"));
    assert_eq!(launches[3].system_prompt_snapshot, None);
    // Launch 4: Fork B rewound before remapped compaction seq -> passes snapshot off.
    assert!(
        launches[4]
            .args
            .iter()
            .any(|arg| arg == "--resume-session-at")
    );
    assert_eq!(launches[4].system_prompt_snapshot.as_deref(), Some("off"));
}

#[test]
fn claude_external_catch_up_invalidates_fingerprint_and_forces_snapshot_off() {
    let home = Home::new();
    let claude = FakeHarness::install(
        &home,
        "claude",
        &Scenario::claude().with_turn(says("One")),
        true,
    );
    let claude_path = claude.path().display().to_string();
    let claude_home = home.root().join("claude-home");

    home.configure(&format!(
        r#"
        [profiles.claude]
        harness = "claude"
        binary_path = "{claude_path}"
        home = "{claude_home}"
        "#,
        claude_home = claude_home.display(),
    ));

    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);

    // Turn 1: New session with Stead's instructions on -> snapshotted fp_on.
    thread.send("First");
    let after_1 = thread.wait_for_turns(1);
    let first_launches: Vec<_> = claude
        .launches()
        .into_iter()
        .filter(|entry| !entry.args.iter().any(|arg| arg == "--version"))
        .collect();
    assert_eq!(first_launches.len(), 1);
    assert_eq!(first_launches[0].system_prompt_snapshot, None);

    let session_id = first_launches[0]
        .args
        .windows(2)
        .find_map(|pair| (pair[0] == "--session-id").then(|| pair[1].clone()))
        .expect("Claude launch should include --session-id");
    let u1 = after_1
        .iter()
        .find(|item| matches!(item.kind, ItemKind::UserMessage { .. }))
        .and_then(|item| item.anchor.as_ref())
        .expect("Turn 1 user anchor")
        .as_str()
        .to_owned();
    let a1 = after_1
        .iter()
        .find(|item| matches!(item.kind, ItemKind::AssistantMessage { .. }))
        .and_then(|item| item.anchor.as_ref())
        .expect("Turn 1 assistant anchor")
        .as_str()
        .to_owned();

    // Simulate another program (`claude --resume <id>`) appending a Turn on disk.
    let transcript = claude_home
        .join("projects/-work")
        .join(format!("{session_id}.jsonl"));
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let lines = [
        json!({
            "type": "user",
            "uuid": u1,
            "parentUuid": null,
            "timestamp": "2026-12-24T10:00:01.000Z",
            "sessionId": session_id,
            "cwd": "/",
            "isSidechain": false,
            "version": "2.1.358",
            "message": { "role": "user", "content": "First" },
        }),
        json!({
            "type": "assistant",
            "uuid": a1,
            "parentUuid": u1,
            "timestamp": "2026-12-24T10:00:02.000Z",
            "sessionId": session_id,
            "cwd": "/",
            "isSidechain": false,
            "version": "2.1.358",
            "message": {
                "id": "msg_1",
                "role": "assistant",
                "model": "claude-sonnet-4-6",
                "content": [{ "type": "text", "text": "One" }],
                "stop_reason": "end_turn",
            },
        }),
        json!({
            "type": "user",
            "uuid": "u-ext-1",
            "parentUuid": a1,
            "timestamp": "2026-12-24T10:00:10.000Z",
            "sessionId": session_id,
            "cwd": "/",
            "isSidechain": false,
            "version": "2.1.358",
            "message": { "role": "user", "content": "From external terminal" },
        }),
        json!({
            "type": "assistant",
            "uuid": "a-ext-1",
            "parentUuid": "u-ext-1",
            "timestamp": "2026-12-24T10:00:11.000Z",
            "sessionId": session_id,
            "cwd": "/",
            "isSidechain": false,
            "version": "2.1.358",
            "message": {
                "id": "msg_ext_1",
                "role": "assistant",
                "model": "claude-sonnet-4-6",
                "content": [{ "type": "text", "text": "External reply" }],
                "stop_reason": "end_turn",
            },
        }),
    ];
    fs::write(
        &transcript,
        lines.iter().map(|v| format!("{v}\n")).collect::<String>(),
    )
    .unwrap();

    // Send Turn 2: Steady catches up the external Turn, clears `instructions_fingerprint`, replaces
    // the stale process, and launches with `--system-prompt-snapshot off`.
    claude.script(&Scenario::claude().with_turn(says("Two")));
    thread.send("Second");
    thread.wait_for_turns(3);

    let launches: Vec<_> = claude
        .launches()
        .into_iter()
        .filter(|entry| !entry.args.iter().any(|arg| arg == "--version"))
        .collect();
    assert_eq!(launches.len(), 2, "{launches:#?}");
    assert_eq!(launches[0].system_prompt_snapshot, None);
    assert_eq!(
        launches[1].system_prompt_snapshot.as_deref(),
        Some("off"),
        "replacement launch after external catch-up must pass --system-prompt-snapshot off"
    );
}

#[test]
fn pi_passes_stead_instructions_flag_alongside_profile_append_system_prompt_and_respects_setting() {
    let home = Home::new();
    let one_turn = |reply: &str| {
        let mut scenario = Scenario::pi().with_turn(says(reply));
        scenario.exit_after_turns = true;
        scenario
    };
    let pi = FakeHarness::install(&home, "pi", &one_turn("Pi 1"), true);
    let pi_path = pi.path().display().to_string();

    home.configure(&format!(
        r#"
        [profiles.pi]
        harness = "pi"
        binary_path = "{pi_path}"
        args = ["--append-system-prompt", "Pi profile prompt"]
        "#,
    ));

    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("pi")));
    thread.send("Hello pi");
    thread.wait_for_turns(1);
    home.wait_for_no_process();

    home.configure(&format!(
        r#"
        [profiles.pi]
        harness = "pi"
        binary_path = "{pi_path}"
        args = ["--append-system-prompt", "Pi profile prompt"]
        instructions.stead = false
        "#,
    ));
    wait_for("pi profile reload", || {
        let req = thread.client.request(RequestBody::HarnessList);
        let Outcome::Result(ResponseBody::HarnessList { harnesses }) = outcome(&thread.client, req)
        else {
            return None;
        };
        let profile = harnesses
            .iter()
            .find(|h| h.id == "pi")?
            .profiles
            .iter()
            .find(|p| p.slug == "pi")?;
        profile.instructions.is_none().then_some(())
    });

    pi.script(&one_turn("Pi 2"));
    thread.send("Hello again pi");
    thread.wait_for_turns(2);
    home.wait_for_no_process();

    let launches: Vec<_> = pi
        .launches()
        .into_iter()
        .filter(|entry| !entry.args.iter().any(|arg| arg == "--version"))
        .collect();
    assert_eq!(launches.len(), 2, "{launches:#?}");

    assert_eq!(
        launches[0].stead_instructions.as_deref(),
        Some(instructions::build().as_str())
    );
    assert_eq!(launches[0].append_system_prompt, vec!["Pi profile prompt"]);

    assert_eq!(launches[1].stead_instructions, None);
    assert_eq!(launches[1].append_system_prompt, vec!["Pi profile prompt"]);
}

#[test]
fn agy_sends_meta_system_prompt_on_new_resume_load_and_fork_and_respects_setting() {
    let home = Home::new();
    let mut scenario = Scenario::acp_v1().with_turn(says("Agy reply"));
    scenario.acp.supports_agy_system_prompt = true;
    scenario.acp.supports_resume = true;
    scenario.acp.supports_load = true;
    scenario.acp.supports_fork = true;
    scenario.exit_after_turns = true;
    let agy = FakeHarness::install(&home, "agy", &scenario, false);
    let agy_path = agy.path().display().to_string();

    home.configure(&format!(
        r#"
        [profiles.agy]
        harness = "agy"
        binary_path = "{agy_path}"
        "#,
    ));

    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("agy")));

    // 1. session/new
    thread.send("Turn 1");
    thread.wait_for_turns(1);
    home.wait_for_no_process();

    // 2. session/resume
    thread.send("Turn 2");
    thread.wait_for_turns(2);
    home.wait_for_no_process();

    // 3. session/load (disable resume so Steady reopens via session/load)
    scenario.acp.supports_resume = false;
    agy.script(&scenario);
    thread.send("Turn 3");
    let items = thread.wait_for_turns(3);
    home.wait_for_no_process();

    // 4. session/fork at latest assistant message
    let latest_assistant = items
        .iter()
        .rev()
        .find(|item| matches!(item.kind, ItemKind::AssistantMessage { .. }))
        .unwrap()
        .id
        .clone();
    let fork = thread.fork(latest_assistant, Some("Agy fork"));
    let fork_follower = Follower::follow(home.connect().0, fork.id);
    fork_follower.send("Turn 4");
    fork_follower.wait_for_turns(4);
    home.wait_for_no_process();

    // 5. Turn instructions.stead off -> session/load omits _meta.antigravity.systemPrompt
    home.configure(&format!(
        r#"
        [profiles.agy]
        harness = "agy"
        binary_path = "{agy_path}"
        instructions.stead = false
        "#,
    ));
    wait_for("agy profile reload", || {
        let req = thread.client.request(RequestBody::HarnessList);
        let Outcome::Result(ResponseBody::HarnessList { harnesses }) = outcome(&thread.client, req)
        else {
            return None;
        };
        let profile = harnesses
            .iter()
            .find(|h| h.id == "agy")?
            .profiles
            .iter()
            .find(|p| p.slug == "agy")?;
        profile.instructions.is_none().then_some(())
    });
    thread.send("Turn 5");
    thread.wait_for_turns(4);
    home.wait_for_no_process();

    let expected = json!(instructions::build());
    let news = agy.rpc_methods("session/new");
    let resumes = agy.rpc_methods("session/resume");
    let loads = agy.rpc_methods("session/load");
    let forks = agy.rpc_methods("session/fork");

    assert_eq!(news.len(), 1);
    assert_eq!(
        news[0].pointer("/params/_meta/antigravity/systemPrompt/append"),
        Some(&expected)
    );
    assert_eq!(resumes.len(), 1);
    assert_eq!(
        resumes[0].pointer("/params/_meta/antigravity/systemPrompt/append"),
        Some(&expected)
    );
    assert_eq!(loads.len(), 2);
    assert_eq!(
        loads[0].pointer("/params/_meta/antigravity/systemPrompt/append"),
        Some(&expected)
    );
    assert_eq!(
        loads[1].pointer("/params/_meta/antigravity/systemPrompt/append"),
        None,
        "instructions.stead = false must omit _meta append: {}",
        loads[1]
    );
    assert_eq!(forks.len(), 1);
    assert_eq!(
        forks[0].pointer("/params/_meta/antigravity/systemPrompt/append"),
        Some(&expected)
    );

    // No prompt should carry <stead_instructions> when agy advertises _meta append.
    for prompt in agy.rpc_methods("session/prompt") {
        let blocks = prompt_blocks(&prompt);
        assert!(
            blocks
                .iter()
                .all(|text| !text.contains(instructions::PROMPT_OPEN_TAG)),
            "unexpected prompt-borne block on agy: {blocks:?}"
        );
    }
}

#[test]
fn acp_native_system_prompt_sends_append_on_v1_and_v2_and_respects_setting() {
    let expected = json!({
        "mode": "append",
        "content": [{ "type": "text", "text": instructions::build() }],
    });

    // Subcase 1: ACP v1 (new, resume, load, fork, and setting off).
    {
        let home = Home::new();
        let mut scenario = Scenario::acp_v1().with_turn(says("V1 reply"));
        scenario.acp.supports_system_prompt = true;
        scenario.acp.supports_resume = true;
        scenario.acp.supports_load = true;
        scenario.acp.supports_fork = true;
        scenario.exit_after_turns = true;
        let acp = FakeHarness::install(&home, "acp-v1", &scenario, false);
        let acp_path = acp.path().display().to_string();

        home.configure(&format!(
            r#"
            [profiles.agent]
            harness = "acp"
            binary_path = "{acp_path}"
            "#,
        ));

        let _steady = home.start(options(&home));
        let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("agent")));

        thread.send("V1 new");
        thread.wait_for_turns(1);
        home.wait_for_no_process();

        thread.send("V1 resume");
        thread.wait_for_turns(2);
        home.wait_for_no_process();

        scenario.acp.supports_resume = false;
        acp.script(&scenario);
        thread.send("V1 load");
        let items = thread.wait_for_turns(3);
        home.wait_for_no_process();

        let latest_assistant = items
            .iter()
            .rev()
            .find(|item| matches!(item.kind, ItemKind::AssistantMessage { .. }))
            .unwrap()
            .id
            .clone();
        let fork = thread.fork(latest_assistant, Some("V1 fork"));
        let fork_follower = Follower::follow(home.connect().0, fork.id);
        fork_follower.send("V1 fork turn");
        fork_follower.wait_for_turns(4);
        home.wait_for_no_process();

        home.configure(&format!(
            r#"
            [profiles.agent]
            harness = "acp"
            binary_path = "{acp_path}"
            instructions.stead = false
            "#,
        ));
        wait_for("acp v1 profile reload", || {
            let req = thread.client.request(RequestBody::HarnessList);
            let Outcome::Result(ResponseBody::HarnessList { harnesses }) =
                outcome(&thread.client, req)
            else {
                return None;
            };
            let profile = harnesses
                .iter()
                .find(|h| h.id == "acp")?
                .profiles
                .iter()
                .find(|p| p.slug == "agent")?;
            profile.instructions.is_none().then_some(())
        });
        thread.send("V1 off");
        thread.wait_for_turns(4);
        home.wait_for_no_process();

        let news = acp.rpc_methods("session/new");
        let resumes = acp.rpc_methods("session/resume");
        let loads = acp.rpc_methods("session/load");
        let forks = acp.rpc_methods("session/fork");

        assert_eq!(news[0].pointer("/params/systemPrompt"), Some(&expected));
        assert_eq!(resumes[0].pointer("/params/systemPrompt"), Some(&expected));
        assert_eq!(loads[0].pointer("/params/systemPrompt"), Some(&expected));
        assert_eq!(loads[1].pointer("/params/systemPrompt"), None);
        assert_eq!(forks[0].pointer("/params/systemPrompt"), Some(&expected));
        for prompt in acp.rpc_methods("session/prompt") {
            let blocks = prompt_blocks(&prompt);
            assert!(
                blocks
                    .iter()
                    .all(|text| !text.contains(instructions::PROMPT_OPEN_TAG)),
                "unexpected prompt-borne block on ACP v1 native: {blocks:?}"
            );
        }
    }

    // Subcase 2: ACP v2 (new, resume, fork, and setting off).
    {
        let home = Home::new();
        let mut scenario = Scenario::acp_v2().with_turn(says("V2 reply"));
        scenario.acp.supports_system_prompt = true;
        scenario.acp.supports_fork = true;
        scenario.exit_after_turns = true;
        let acp = FakeHarness::install(&home, "acp-v2", &scenario, false);
        let acp_path = acp.path().display().to_string();

        home.configure(&format!(
            r#"
            [profiles.agent]
            harness = "acp"
            binary_path = "{acp_path}"
            "#,
        ));

        let _steady = home.start(options(&home));
        let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("agent")));

        thread.send("V2 new");
        thread.wait_for_turns(1);
        home.wait_for_no_process();

        thread.send("V2 resume");
        let items = thread.wait_for_turns(2);
        home.wait_for_no_process();

        let latest_assistant = items
            .iter()
            .rev()
            .find(|item| matches!(item.kind, ItemKind::AssistantMessage { .. }))
            .unwrap()
            .id
            .clone();
        let fork = thread.fork(latest_assistant, Some("V2 fork"));
        let fork_follower = Follower::follow(home.connect().0, fork.id);
        fork_follower.send("V2 fork turn");
        fork_follower.wait_for_turns(3);
        home.wait_for_no_process();

        home.configure(&format!(
            r#"
            [profiles.agent]
            harness = "acp"
            binary_path = "{acp_path}"
            instructions.stead = false
            "#,
        ));
        wait_for("acp v2 profile reload", || {
            let req = thread.client.request(RequestBody::HarnessList);
            let Outcome::Result(ResponseBody::HarnessList { harnesses }) =
                outcome(&thread.client, req)
            else {
                return None;
            };
            let profile = harnesses
                .iter()
                .find(|h| h.id == "acp")?
                .profiles
                .iter()
                .find(|p| p.slug == "agent")?;
            profile.instructions.is_none().then_some(())
        });
        thread.send("V2 off");
        thread.wait_for_turns(3);
        home.wait_for_no_process();

        let news = acp.rpc_methods("session/new");
        let resumes = acp.rpc_methods("session/resume");
        let forks = acp.rpc_methods("session/fork");

        assert_eq!(news[0].pointer("/params/systemPrompt"), Some(&expected));
        assert_eq!(resumes[0].pointer("/params/systemPrompt"), Some(&expected));
        assert_eq!(resumes[1].pointer("/params/systemPrompt"), None);
        assert_eq!(forks[0].pointer("/params/systemPrompt"), Some(&expected));
    }
}

#[test]
fn acp_prompt_fallback_delivers_once_skips_slash_commands_resends_on_every_trigger_and_hides_block()
{
    let home = Home::new();
    let wrapped = instructions::wrap_prompt_block(&instructions::build());
    let mut scenario = Scenario::acp_v2()
        .with_turn(says("Help output")) // Turn 1: /help (slash command -> no block)
        .with_turn(says("Reply 1")) // Turn 2: First ordinary -> carries block
        .with_turn(says("Reply 2")) // Turn 3: Second ordinary -> no block
        .with_turn(says("Reply 3")) // Turn 4: Rewind to after Turn 2 -> no block
        .with_turn(
            TurnSpec::new()
                .with_action(Action::compact())
                .with_action(Action::text(["Reply 4 compacted"])),
        ) // Turn 5: Rewind to before Turn 2 -> carries block + compacts
        .with_turn(says("Reply 5")) // Turn 6: After compaction -> carries block
        .with_turn(says("Reply 6")) // Turn 7: After Steady restart (same text) -> no block
        .with_turn(says("Reply 7")) // Turn 8: After Fresh session -> carries block
        .with_turn(says("Reply 8")) // Turn 9: After text fingerprint changed -> carries block
        .with_turn(says("Reply Off")); // Turn 10: Setting off -> no block
    scenario.acp.supports_system_prompt = false;
    scenario.acp.supports_agy_system_prompt = false;
    scenario.acp.emit_rewind_cursors = true;
    scenario.state_file = Some(home.root().join("acp-fallback-state.json"));
    let acp = FakeHarness::install(&home, "acp-fallback", &scenario, false);
    let acp_path = acp.path().display().to_string();

    // Second profile on a distinct Harness (`gemini`) has a different Continuation key, so
    // switching to it triggers a Handoff (new Harness session with digest).
    let mut handoff_scenario = Scenario::acp_v2().with_turn(says("Handoff reply"));
    handoff_scenario.acp.supports_system_prompt = false;
    let acp_handoff = FakeHarness::install(&home, "acp-handoff", &handoff_scenario, false);
    let handoff_path = acp_handoff.path().display().to_string();

    home.configure(&format!(
        r#"
        [profiles.agent]
        harness = "acp"
        binary_path = "{acp_path}"

        [profiles.other]
        harness = "gemini"
        binary_path = "{handoff_path}"

        [profiles.silent]
        harness = "acp"
        binary_path = "{acp_path}"
        instructions.stead = false
        "#,
    ));

    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("agent")));

    // Turn 1: Slash command never carries the block.
    thread.send("/help");
    let items_after_1 = thread.wait_for_turns(1);
    let turn1_assistant = items_after_1
        .iter()
        .rev()
        .find(|item| matches!(item.kind, ItemKind::AssistantMessage { .. }))
        .unwrap()
        .id
        .clone();

    // Turn 2: First ordinary message carries the block after the user's text.
    thread.send("First ordinary");
    let items_after_2 = thread.wait_for_turns(2);
    let turn2_assistant = items_after_2
        .iter()
        .rev()
        .find(|item| matches!(item.kind, ItemKind::AssistantMessage { .. }))
        .unwrap()
        .id
        .clone();

    // Turn 3: Subsequent ordinary message does NOT carry it again.
    thread.send("Second ordinary");
    thread.wait_for_turns(3);

    // Rewind to AFTER Turn 2 (keeps the message that carried the block) -> Turn 4 must NOT resend.
    let req = thread.client.request(RequestBody::ThreadRewind {
        thread_id: thread.thread_id.clone(),
        target_item_id: turn2_assistant,
        mode: RewindMode::ConversationOnly,
    });
    assert!(matches!(
        outcome(&thread.client, req),
        Outcome::Result(ResponseBody::ThreadRewound { .. })
    ));
    thread.send("After rewind keeping delivery");
    thread.wait_for_turns(4);

    // Rewind to BEFORE Turn 2 (drops the message that carried the block) -> Turn 5 MUST resend!
    // Turn 5 also emits a visible compaction (`compaction_update` `status: "completed"`).
    let req = thread.client.request(RequestBody::ThreadRewind {
        thread_id: thread.thread_id.clone(),
        target_item_id: turn1_assistant,
        mode: RewindMode::ConversationOnly,
    });
    assert!(matches!(
        outcome(&thread.client, req),
        Outcome::Result(ResponseBody::ThreadRewound { .. })
    ));
    thread.send("After rewind dropping delivery");
    thread.wait_for_turns(5);

    // Turn 6: After visible compaction -> MUST resend!
    thread.send("After compaction");
    thread.wait_for_turns(6);

    // Stop Steady AND kill holder so the next message starts a brand new Steady + resumed process.
    let thread_id = thread.stop_with(steady);
    for socket in home.holder_sockets() {
        let _ = common::end_holder(&socket);
    }
    home.wait_for_no_process();

    // Turn 7: Across Steady restart + session/resume with same text -> must NOT resend!
    let steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id.clone());
    thread.send("After restart");
    thread.wait_for_turns(7);

    // Turn 8: After Fresh session -> MUST resend!
    assert!(matches!(
        thread.try_fresh_session(),
        Outcome::Result(ResponseBody::ThreadFreshSessionStarted)
    ));
    thread.send("After fresh session");
    thread.wait_for_turns(8);

    // Turn 9: Simulate instructions text change by mutating stored fingerprint in DB and
    // restarting the process -> MUST resend!
    steady
        .database()
        .write({
            let thread_id = thread_id.clone();
            move |tx| {
                harness_sessions::set_prompt_instructions(
                    tx,
                    &thread_id,
                    Some(&PromptInstructions {
                        fingerprint: "older-stead-version-fingerprint".to_owned(),
                        item_id: None,
                        anchor: None,
                    }),
                )
            }
        })
        .unwrap();
    let thread_id = thread.stop_with(steady);
    for socket in home.holder_sockets() {
        let _ = common::end_holder(&socket);
    }
    home.wait_for_no_process();

    let steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id.clone());
    thread.send("After text changed");
    let final_items = thread.wait_for_turns(9);

    // Verify Thread log NEVER contains the block, and FTS search NEVER finds it.
    assert_items_hide_instructions(&final_items);
    for forbidden in ["You are running in Stead", "stead_instructions"] {
        let req = thread.client.request(RequestBody::ThreadSearch {
            query: forbidden.to_owned(),
            project_id: None,
            harness: None,
            kinds: Vec::new(),
            origin: None,
            limit: None,
        });
        let Outcome::Result(ResponseBody::ThreadSearchResults { hits, .. }) =
            outcome(&thread.client, req)
        else {
            panic!("expected search results");
        };
        assert!(
            hits.is_empty(),
            "search for {forbidden:?} unexpectedly matched: {hits:#?}"
        );
    }
    // Positive sanity check: searching actual user content DOES find the Thread.
    let req = thread.client.request(RequestBody::ThreadSearch {
        query: "After text changed".to_owned(),
        project_id: None,
        harness: None,
        kinds: Vec::new(),
        origin: None,
        limit: None,
    });
    let Outcome::Result(ResponseBody::ThreadSearchResults { hits, .. }) =
        outcome(&thread.client, req)
    else {
        panic!("expected search results");
    };
    assert_eq!(hits.len(), 1);

    // Turn 10 (Handoff to `other` profile): sends block again AFTER user blocks, and the Handoff
    // digest itself NEVER contains the block.
    thread.set(ThreadOptions {
        profile: Some("other".to_owned()),
        ..ThreadOptions::default()
    });
    thread.send("After handoff");
    let handoff_items = thread.wait_for_turns(10);
    assert_items_hide_instructions(&handoff_items);

    // Separate Thread with `instructions.stead = false`: never sends the block.
    let silent = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("silent")));
    silent.send("With setting off");
    silent.wait_for_turns(1);
    drop(silent);
    drop(thread);
    drop(steady);

    let prompts = acp.rpc_methods("session/prompt");
    assert_eq!(prompts.len(), 10, "{prompts:#?}");

    // 1. /help -> no block
    assert_eq!(prompt_blocks(&prompts[0]), vec!["/help"]);
    // 2. First ordinary -> block after user text
    assert_eq!(
        prompt_blocks(&prompts[1]),
        vec!["First ordinary", wrapped.as_str()]
    );
    // 3. Second ordinary -> no block
    assert_eq!(prompt_blocks(&prompts[2]), vec!["Second ordinary"]);
    // 4. Rewind keeping delivery -> no block
    assert_eq!(
        prompt_blocks(&prompts[3]),
        vec!["After rewind keeping delivery"]
    );
    // 5. Rewind dropping delivery -> resent!
    assert_eq!(
        prompt_blocks(&prompts[4]),
        vec!["After rewind dropping delivery", wrapped.as_str()]
    );
    // 6. After visible compaction -> resent!
    assert_eq!(
        prompt_blocks(&prompts[5]),
        vec!["After compaction", wrapped.as_str()]
    );
    // 7. After Steady restart -> NOT resent!
    assert_eq!(prompt_blocks(&prompts[6]), vec!["After restart"]);
    // 8. After Fresh session -> resent!
    assert_eq!(
        prompt_blocks(&prompts[7]),
        vec!["After fresh session", wrapped.as_str()]
    );
    // 9. After text fingerprint change -> resent!
    assert_eq!(
        prompt_blocks(&prompts[8]),
        vec!["After text changed", wrapped.as_str()]
    );
    // 10. Separate Thread with instructions.stead = false -> no block!
    assert_eq!(prompt_blocks(&prompts[9]), vec!["With setting off"]);

    // Verify Handoff prompt on `acp-handoff`:
    let handoff_prompts = acp_handoff.rpc_methods("session/prompt");
    assert_eq!(handoff_prompts.len(), 1);
    let blocks = prompt_blocks(&handoff_prompts[0]);
    assert_eq!(
        blocks.last().copied(),
        Some(wrapped.as_str()),
        "Handoff prompt must end with <stead_instructions> block: {blocks:?}"
    );
    // Every block before the final <stead_instructions> block (including the Handoff digest!)
    // must be free of Stead's instructions.
    for block in &blocks[..blocks.len() - 1] {
        assert!(
            !block.contains(instructions::PROMPT_OPEN_TAG)
                && !block.contains("You are running in Stead"),
            "Handoff digest leaked instructions: {block:?}"
        );
    }
}

#[test]
fn non_headless_launches_and_auto_titles_never_carry_stead_instructions() {
    let home = Home::new();

    // Claude handles both one-shot auto-title generation and version probes.
    let claude_scenario = Scenario::claude().with_one_shot(OneShotSpec::ok("\"Clean title\""));
    let claude = FakeHarness::install(&home, "claude", &claude_scenario, true);
    let pi = FakeHarness::install(&home, "pi", &Scenario::sign_in(), true);

    // ACP fallback Thread triggers Turn 1 auto-titling while carrying <stead_instructions> on the
    // wire.
    let mut acp_scenario = Scenario::acp_v2().with_turn(says("Here is the fix."));
    acp_scenario.acp.supports_system_prompt = false;
    let acp = FakeHarness::install(&home, "acp-agent", &acp_scenario, false);

    home.configure(&format!(
        r#"
        text_generation = {{ profile = "claude" }}

        [profiles.claude]
        harness = "claude"
        binary_path = "{claude}"

        [profiles.pi]
        harness = "pi"
        binary_path = "{pi}"

        [profiles.agent]
        harness = "acp"
        binary_path = "{acp}"
        "#,
        claude = claude.path().display(),
        pi = pi.path().display(),
        acp = acp.path().display(),
    ));

    let _steady = home.start(Options {
        auto_titles: true,
        ..options(&home)
    });
    let (client, _) = home.connect();

    // 1. Version probe via harness_list.
    let req = client.request(RequestBody::HarnessList);
    assert!(matches!(
        outcome(&client, req),
        Outcome::Result(ResponseBody::HarnessList { .. })
    ));

    // 2. Interactive sign-in launch for pi.
    let req = client.request(RequestBody::ProfileSignIn {
        profile: "pi".to_owned(),
    });
    assert!(matches!(
        outcome(&client, req),
        Outcome::Result(ResponseBody::ProfileSignInStarted { .. })
    ));
    let pi_launches = pi.wait_for_launches(2);
    for entry in &pi_launches {
        assert_eq!(
            entry.stead_instructions, None,
            "probe/sign-in launch must never carry --stead-instructions: {entry:?}"
        );
        assert!(
            entry.append_system_prompt.is_empty(),
            "probe/sign-in launch must never carry --append-system-prompt: {entry:?}"
        );
    }

    // 3. Auto-title one-shot triggered by Turn 1 on the ACP prompt-fallback Thread.
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("agent")));
    thread.send("Fix the sidebar layout");
    thread.wait_for_turns(1);

    wait_for("auto title generated", || {
        (thread.thread().title.as_deref() == Some("Clean title")).then_some(())
    });

    // Verify the ACP prompt DID carry <stead_instructions>, while the Claude one-shot prompt and
    // CLI flags NEVER carried it!
    let acp_prompts = acp.rpc_methods("session/prompt");
    assert_eq!(acp_prompts.len(), 1);
    assert_eq!(
        prompt_blocks(&acp_prompts[0]).len(),
        2,
        "ACP fallback Turn 1 should have carried <stead_instructions>"
    );

    let one_shots: Vec<_> = claude
        .stdin_entries()
        .into_iter()
        .filter(|entry| entry.control_subtype.as_deref() == Some("one_shot"))
        .collect();
    assert_eq!(one_shots.len(), 1);
    let one_shot_prompt = one_shots[0].prompt_text.as_deref().unwrap_or_default();
    assert!(one_shot_prompt.contains("Fix the sidebar layout"));
    assert!(
        !one_shot_prompt.contains(instructions::PROMPT_OPEN_TAG)
            && !one_shot_prompt.contains("You are running in Stead"),
        "title generation prompt leaked instructions: {one_shot_prompt}"
    );

    // Every Claude launch (probe + one-shot) must have no Stead --append-system-prompt.
    let claude_launches = claude.launches();
    assert!(claude_launches.len() >= 2, "{claude_launches:#?}");
    for entry in &claude_launches {
        assert!(
            entry.append_system_prompt.is_empty(),
            "probe/one-shot launch must never carry Stead instructions: {entry:?}"
        );
        assert_eq!(entry.system_prompt_snapshot, None);
    }
}
