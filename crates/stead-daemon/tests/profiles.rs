//! What Threads run on, through `stead-client` against a real Steady: Harness profiles, models,
//! effort, access levels, plan mode and Fresh sessions, and the processes that are replaced for
//! them.

mod common;

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::claude::{
    FakeClaude, Follower, on_profile, outcomes, says, session_after, shape, turns,
};
use common::pi::{FakePi, pi_scenario};
use common::{Home, kind_of, next_event, outcome, wait_for, write_script};
use serde_json::{Value, json};
use stead_client::{Client, ClientEvent};
use stead_daemon::database::{Database, MIGRATIONS, harness_sessions, holders, outbox, threads};
use stead_daemon::serve::{Options, RunningSteady};
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{Action, Scenario, TurnSpec};
use stead_protocol::Timestamp;
use stead_protocol::environment_index::IndexChange;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, ResponseBody};
use stead_protocol::settings::{SETTINGS_STATUS_KIND, SecretText, SettingsEdit};
use stead_protocol::thread::{AccessLevel, Thread, ThreadOptions, ThreadState};
use stead_protocol::thread_log::{
    InterruptReason, Item, ItemKind, NoticeLevel, ThreadId, TurnOutcome,
};

/// How the tests' Steady runs, answering the requests a released one does.
fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

/// Makes `text` the `steady.toml` of a running Steady, and returns once it applies.
fn reconfigure(home: &Home, text: &str) {
    let (client, _) = home.connect();
    client.subscribe_environment_index();
    let next_change = || loop {
        if let ClientEvent::EnvironmentIndexChange { change, .. } = next_event(&client)
            && kind_of(&change) == SETTINGS_STATUS_KIND
        {
            break change;
        }
    };
    // Steady says when it refuses a file, and when a good one follows.
    home.configure("log = 1");
    assert!(matches!(next_change(), IndexChange::Upsert { .. }));
    home.configure(text);
    assert!(matches!(next_change(), IndexChange::Delete { .. }));
}

/// What `options` are refused for when a new Thread is to run on them.
fn refused_new(client: &Client, options: ThreadOptions) -> ErrorCode {
    let request = client.request(RequestBody::ThreadCreate {
        cwd: "/".to_owned(),
        title: None,
        options: Some(Box::new(options)),
        workspace: None,
    });
    refusal(outcome(client, request))
}

fn refusal(outcome: Outcome) -> ErrorCode {
    match outcome {
        Outcome::Error(error) => error.code,
        Outcome::Result(result) => panic!("it wasn't refused: {result:?}"),
    }
}

fn result(client: &Client, body: RequestBody) -> ResponseBody {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Result(result) => result,
        Outcome::Error(error) => panic!("the request failed: {error:?}"),
    }
}

/// The Harness session of each item.
fn sessions(items: &[Item]) -> Vec<u32> {
    items.iter().map(|item| item.session_index).collect()
}

/// A Turn that says it is working, until it is interrupted.
fn works() -> TurnSpec {
    says("Working").with_action(Action::wait_for_interrupt())
}

const BY_USER: TurnOutcome = TurnOutcome::Interrupted {
    reason: InterruptReason::User,
};

#[test]
fn a_new_thread_launches_its_harness_as_its_profile_and_options_say() {
    let home = Home::new();
    let own = home.claude().with_file_name("own-claude");
    let claude = FakeClaude::install_at(&own, &turns(&["Hello"]));
    home.configure(&format!(
        r#"
            [profiles.work]
            harness = "claude"
            binary_path = "{}"
            args = ["--no-chrome"]
            home = "~/.claude-work"
            env = {{ PLAIN = "text", TOKEN = {{ secret = "token" }} }}
            "#,
        own.display()
    ));
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let secret = RequestBody::SecretSet {
        name: "token".to_owned(),
        value: SecretText("t0k3n".to_owned()),
    };
    assert_eq!(result(&client, secret), ResponseBody::SecretSet);

    let thread = Follower::of_a_new_thread_with(
        client,
        Some(ThreadOptions {
            profile: Some("work".to_owned()),
            model: Some("opus".to_owned()),
            effort: Some("high".to_owned()),
            access_level: Some(AccessLevel::Supervised),
            plan_mode: Some(true),
            ..ThreadOptions::default()
        }),
    );
    let created = thread.thread();
    assert_eq!(created.profile, "work");
    assert_eq!(created.model.as_deref(), Some("opus"));
    assert_eq!(created.effort.as_deref(), Some("high"));
    assert_eq!(created.access_level, AccessLevel::Supervised);
    assert!(created.plan_mode);

    thread.send("Hi");
    assert_eq!(
        shape(&thread.wait_for_turns(1)),
        [
            "user: Hi",
            "started",
            "assistant: Hello",
            "context: 10/None",
            "completed"
        ]
    );
    let (_, args) = &claude.launches()[0];
    assert!(args.starts_with("--no-chrome "), "{args}");
    for (flag, value) in [
        ("--model", "opus"),
        ("--effort", "high"),
        ("--permission-mode", "default"),
    ] {
        assert_eq!(session_after(args, flag).as_deref(), Some(value), "{args}");
    }
    assert_eq!(claude.env("TOKEN").as_deref(), Some("t0k3n"));
    assert_eq!(claude.env("PLAIN").as_deref(), Some("text"));
    let config_dir = claude.env("CLAUDE_CONFIG_DIR").unwrap();
    assert!(config_dir.ends_with("/user/.claude-work"), "{config_dir}");
    assert_eq!(
        claude.received(),
        ["initialize", "set_permission_mode plan", "Hi"]
    );
}

#[test]
fn the_settings_choose_for_a_new_thread_that_does_not() {
    let home = Home::new();
    FakeClaude::install(&home, &turns(&[]));
    home.configure(
        r#"
        [threads]
        default_model = { profile = "work", model = "opus", options = { effort = "high" } }
        default_access = "auto_accept_edits"

        [profiles.work]
        harness = "claude"
        "#,
    );
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home).thread();
    assert_eq!(
        (thread.profile.as_str(), thread.access_level),
        ("work", AccessLevel::AutoAcceptEdits)
    );
    assert_eq!(thread.model.as_deref(), Some("opus"));
    assert_eq!(thread.effort.as_deref(), Some("high"));
    // The model is one of the other profile's.
    let options = Some(on_profile("claude"));
    let thread = Follower::of_a_new_thread_with(home.connect().0, options).thread();
    assert_eq!((thread.model, thread.effort), (None, None));
}

#[test]
fn a_thread_only_gets_what_its_harness_has() {
    let home = Home::new();
    FakeClaude::install(&home, &turns(&[]));
    write_script(&home.claude().with_file_name("pi"), "exit 1");
    home.configure("[profiles.off]\nharness = \"claude\"\nenabled = false");
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    for (slug, code) in [
        ("nobody", ErrorCode::UnknownProfile),
        ("off", ErrorCode::ProfileUnavailable),
        // Its binary isn't there.
        ("opencode", ErrorCode::ProfileUnavailable),
    ] {
        assert_eq!(refused_new(&client, on_profile(slug)), code, "{slug}");
    }
    let pi = on_profile("pi");
    for unsupported in [
        ThreadOptions {
            access_level: Some(AccessLevel::Supervised),
            ..pi.clone()
        },
        ThreadOptions {
            plan_mode: Some(true),
            ..pi.clone()
        },
        ThreadOptions {
            model: Some(" ".to_owned()),
            ..ThreadOptions::default()
        },
    ] {
        let code = refused_new(&client, unsupported.clone());
        assert_eq!(code, ErrorCode::UnsupportedOption, "{unsupported:?}");
    }

    // A switch never gives the agent more freedom than the user chose.
    let supervised = ThreadOptions {
        access_level: Some(AccessLevel::Supervised),
        model: Some("opus".to_owned()),
        ..ThreadOptions::default()
    };
    let thread = Follower::of_a_new_thread_with(client, Some(supervised));
    let before = thread.thread();
    assert_eq!(
        refusal(thread.try_set(pi.clone())),
        ErrorCode::UnsupportedOption
    );
    assert_eq!(thread.thread(), before);
    let switched = thread.set(ThreadOptions {
        access_level: Some(AccessLevel::FullAccess),
        ..pi
    });
    assert_eq!(switched.profile, "pi");
    assert_eq!(switched.model, None, "the model was one of Claude's");
    let nowhere = ThreadId::new("01HF7YAT00NOSUCHTHREAD0000");
    let nowhere = Follower::follow(home.connect().0, nowhere);
    assert_eq!(
        refusal(nowhere.try_set(ThreadOptions::default())),
        ErrorCode::UnknownThread
    );
    assert_eq!(
        refusal(nowhere.try_fresh_session()),
        ErrorCode::UnknownThread
    );
}

#[test]
fn a_switch_within_the_continuation_key_resumes_the_session_after_the_turn() {
    let home = Home::new();
    let scenario = Scenario::claude().with_turn(works());
    let claude = FakeClaude::install(&home, &scenario);
    home.configure("[profiles.loud]\nharness = \"claude\"\nargs = [\"--no-chrome\"]");
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("Working");
    claude.script(&turns(&["Loud", "Quiet"]));
    assert_eq!(thread.set(on_profile("loud")).profile, "loud");
    // The message waits for the next process, and the interrupt is for the Turn of this one.
    thread.send("Next");
    thread.interrupt();
    let items = thread.wait_for_turns(2);
    assert_eq!(outcomes(&items), [BY_USER, TurnOutcome::Completed]);
    let said = shape(&items);
    assert_eq!(
        said[3..],
        [
            "profile: claude to loud (Native)",
            "context: 10/None",
            "interrupted: User",
            "user: Next",
            "started",
            "assistant: Loud",
            "context: 10/None",
            "completed"
        ]
    );
    assert!(sessions(&items).iter().all(|&index| index == 0));
    assert_eq!(
        claude.received(),
        ["initialize", "Go", "interrupt", "initialize", "Next"]
    );
    let launches = claude.launches();
    let session = session_after(&launches[0].1, "--session-id");
    assert_eq!(session_after(&launches[1].1, "--resume"), session);
    assert!(launches[1].1.starts_with("--no-chrome "));

    // Between Turns, the process ends at once, and nothing runs until the next message.
    thread.set(on_profile("claude"));
    home.wait_for_no_process();
    assert_eq!(claude.launches().len(), 2);
    claude.script(&turns(&["Quiet"]));
    thread.send("Again");
    let items = thread.wait_for_turns(3);
    assert_eq!(shape(&items).last().unwrap(), "completed");
    assert_eq!(session_after(&claude.launches()[2].1, "--resume"), session);
}

#[test]
fn a_switch_to_another_continuation_key_goes_on_in_another_session() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(works()));
    home.configure("[profiles.work]\nharness = \"claude\"\nhome = \"~/.claude-work\"");
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("Working");
    claude.script(&turns(&["Elsewhere"]));
    thread.set(on_profile("work"));
    thread.send("Next");
    thread.interrupt();
    let items = thread.wait_for_turns(2);
    let said = shape(&items);
    assert_eq!(
        said,
        [
            "user: Go",
            "started",
            "assistant: Working",
            "profile: claude to work (Handoff)",
            "context: 10/None",
            "interrupted: User",
            "user: Next",
            "handoff: ProfileSwitch Some(0) to 1",
            "started",
            "assistant: Elsewhere",
            "context: 10/None",
            "completed"
        ]
    );
    // The Turn that ran goes on in the old session.
    assert_eq!(sessions(&items), [0, 0, 0, 1, 0, 0, 1, 1, 1, 1, 1, 1]);
    let launches = claude.launches();
    let session = |launch: usize| session_after(&launches[launch].1, "--session-id");
    assert!(session(1).is_some() && session(1) != session(0));

    // Back again without a process, the session is another one too.
    thread.set(on_profile("claude"));
    home.wait_for_no_process();
    claude.script(&turns(&["Back"]));
    thread.send("Again");
    let items = thread.wait_for_turns(3);
    assert_eq!(
        shape(&items)[12..14],
        [
            "profile: work to claude (Handoff)",
            "handoff: ProfileSwitch Some(1) to 2"
        ]
    );
    assert_eq!(sessions(&items)[12..], [2; 7]);
    let launches = claude.launches();
    assert!(session_after(&launches[2].1, "--session-id").is_some());
}

#[test]
fn a_switch_and_back_during_a_turn_keeps_the_session() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(works())
        .with_turn(says("Still here"));
    let claude = FakeClaude::install(&home, &scenario);
    home.configure("[profiles.work]\nharness = \"claude\"\nhome = \"~/.claude-work\"");
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("Working");
    thread.set(on_profile("work"));
    thread.send("Next");
    thread.set(on_profile("claude"));
    thread.interrupt();
    let items = thread.wait_for_turns(2);
    let said = shape(&items);
    assert_eq!(
        said[3..7],
        [
            "profile: claude to work (Handoff)",
            "profile: work to claude (Native)",
            "context: 10/None",
            "interrupted: User"
        ]
    );
    assert_eq!(said.last().unwrap(), "completed");
    // All but the first switch, which is still marked for the session that never came.
    let mut sessions = sessions(&items);
    assert_eq!(sessions.remove(3), 1);
    assert!(sessions.iter().all(|&index| index == 0));
    assert_eq!(claude.launches().len(), 1);
}

/// A scenario whose models have levels of effort.
fn with_effort(mut scenario: Scenario) -> Scenario {
    scenario.initialize.models = vec![json!({ "value": "opus", "supportsEffort": true })];
    scenario
}

#[test]
fn a_harness_that_can_change_its_settings_does_so_at_once() {
    let home = Home::new();
    let scenario = with_effort(Scenario::claude().with_turn(works()).with_turn(says("Two")));
    let claude = FakeClaude::install(&home, &scenario);
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("Working");
    let changed = thread.set(ThreadOptions {
        profile: None,
        model: Some("opus".to_owned()),
        effort: Some("high".to_owned()),
        access_level: Some(AccessLevel::Supervised),
        plan_mode: Some(true),
        ..ThreadOptions::default()
    });
    assert_eq!(thread.thread(), changed);
    // It needs none of them again.
    thread.set(ThreadOptions {
        plan_mode: Some(true),
        ..ThreadOptions::default()
    });
    thread.interrupt();
    thread.wait_for_turns(1);
    thread.send("Again");
    let items = thread.wait_for_turns(2);
    assert_eq!(shape(&items).last().unwrap(), "completed");
    let received = claude.received();
    let received: Vec<&str> = received
        .iter()
        .map(String::as_str)
        // The adapter asks for these by itself.
        .filter(|what| *what != "get_settings")
        .collect();
    let model = r#"apply_flag_settings {"model":"opus"}"#;
    let effort = r#"apply_flag_settings {"effortLevel":"high"}"#;
    let supervised = "set_permission_mode default";
    let plan = "set_permission_mode plan";
    let at = |want: &str| {
        received
            .iter()
            .position(|it| *it == want)
            .unwrap_or_else(|| panic!("missing {want} in {received:?}"))
    };
    assert_eq!(received.len(), 8, "{received:?}");
    assert_eq!((received[0], received[1]), ("initialize", "Go"));
    assert_eq!(received.last(), Some(&"Again"));
    // `SetEffort` waits for `SetModel`'s `get_settings`, so it can land on either side of
    // `set_permission_mode` or `interrupt`.
    assert!(
        at("Go") < at(model) && at(model) < at(effort),
        "{received:?}"
    );
    assert!(at(effort) < at("Again"), "{received:?}");
    assert!(
        at("Go") < at(supervised) && at(supervised) < at(plan) && at(plan) < at("interrupt"),
        "{received:?}"
    );
    assert_eq!(claude.launches().len(), 1);

    // The next process is launched with them, after a restart of Steady too.
    let thread_id = thread.stop_with(steady);
    let (holder, _) = claude.launches()[0];
    // SAFETY: kill(2) has no memory effects.
    unsafe { libc::kill(holder, libc::SIGKILL) };
    claude.script(&turns(&["Three"]));
    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id);
    let idle = Thread {
        state: ThreadState::Idle,
        ..changed
    };
    assert_eq!(thread.thread(), idle);
    thread.send("More");
    thread.wait_for_turns(3);
    let (_, args) = &claude.launches()[1];
    for (flag, value) in [
        ("--model", "opus"),
        ("--effort", "high"),
        ("--permission-mode", "default"),
    ] {
        assert_eq!(session_after(args, flag).as_deref(), Some(value), "{args}");
    }
    let received = claude.received();
    let plan = "set_permission_mode plan".to_owned();
    assert!(received.ends_with(&["initialize".to_owned(), plan, "More".to_owned()]));
}

#[test]
fn an_option_that_the_live_session_lacks_is_refused() {
    let home = Home::new();
    // Its models have no levels of effort, and no auto mode.
    FakeClaude::install(&home, &turns(&["One"]));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    thread.wait_for_turns(1);
    for options in [
        ThreadOptions {
            effort: Some("high".to_owned()),
            ..ThreadOptions::default()
        },
        ThreadOptions {
            access_level: Some(AccessLevel::Auto),
            ..ThreadOptions::default()
        },
    ] {
        assert_eq!(
            refusal(thread.try_set(options)),
            ErrorCode::UnsupportedOption
        );
    }
}

#[test]
fn a_fresh_session_leaves_everything_before_it_behind() {
    let home = Home::new();
    let scenario = Scenario::claude().with_turn(works());
    let claude = FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Go");
    thread.wait_for_text("Working");
    assert_eq!(
        refusal(thread.try_fresh_session()),
        ErrorCode::ThreadWorking
    );
    thread.interrupt();
    thread.wait_for_turns(1);

    claude.script(&turns(&["Who are you?"]));
    let started = Outcome::Result(ResponseBody::ThreadFreshSessionStarted);
    assert_eq!(thread.try_fresh_session(), started);
    // It races the end of the last process.
    thread.send("Hi");
    let items = thread.wait_for_turns(2);
    assert_eq!(
        shape(&items)[5..],
        [
            "fresh session",
            "user: Hi",
            "started",
            "assistant: Who are you?",
            "context: 10/None",
            "completed"
        ]
    );
    assert_eq!(sessions(&items), [0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1]);
    let launches = claude.launches();
    assert_eq!(launches.len(), 2);
    let session = |launch: usize| session_after(&launches[launch].1, "--session-id");
    assert!(session(1).is_some() && session(1) != session(0));

    // Without a process, and more than once.
    thread.try_fresh_session();
    home.wait_for_no_process();
    assert_eq!(thread.try_fresh_session(), started);
    claude.script(&turns(&["Hello"]));
    thread.send("Hi again");
    let items = thread.wait_for_turns(3);
    let current = items.last().unwrap().session_index;
    assert!(sessions(&items)[13..].iter().all(|&index| index == current));
    assert!(session_after(&claude.launches()[2].1, "--session-id").is_some());
}

#[test]
fn a_change_to_a_profiles_settings_replaces_its_processes_between_turns() {
    let home = Home::new();
    let scenario = Scenario::claude().with_turn(works()).with_turn(says("One"));
    let claude = FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let busy = Follower::of_a_new_thread(&home);
    busy.send("Go");
    busy.wait_for_text("Working");

    // Nobody but the user sees these.
    reconfigure(
        &home,
        "[profiles.claude]\nname = \"Mine\"\ncolor = \"blue\"",
    );
    busy.interrupt();
    busy.wait_for_turns(1);
    busy.send("More");
    busy.wait_for_turns(2);
    assert_eq!(claude.launches().len(), 1);

    claude.script(&Scenario::claude().with_turn(works()));
    reconfigure(&home, "[profiles.claude]\nargs = [\"--no-chrome\"]");
    home.wait_for_no_process();
    assert_eq!(
        claude.launches().len(),
        1,
        "nothing runs until it is needed"
    );
    busy.send("Again");
    busy.wait_for_turns(2);
    wait_for("the next process", || {
        (claude.launches().len() == 2).then_some(())
    });
    let launches = claude.launches();
    assert!(launches[1].1.starts_with("--no-chrome "));
    let session = session_after(&launches[0].1, "--session-id");
    assert_eq!(session_after(&launches[1].1, "--resume"), session);

    // A Turn that runs goes on with the old settings.
    busy.wait_until("the third Turn", |items| {
        let texts = shape(items);
        texts
            .iter()
            .filter(|it| *it == "assistant: Working")
            .count()
            == 2
    });
    claude.script(&turns(&["Done"]));
    reconfigure(&home, "[profiles.claude]\nargs = [\"--verbose\"]");
    assert_eq!(busy.state(), ThreadState::Working);
    assert_eq!(claude.launches().len(), 2);
    busy.send("And again");
    busy.interrupt();
    let items = busy.wait_for_turns(4);
    assert_eq!(shape(&items).last().unwrap(), "completed");
    assert_eq!(claude.launches().len(), 3);
}

#[test]
fn a_change_made_while_no_steady_ran_replaces_the_process_too() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &turns(&["One"]));
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    thread.wait_for_turns(1);
    let thread_id = thread.stop_with(steady);
    home.configure("[profiles.claude]\nargs = [\"--no-chrome\"]");

    let _steady = home.start(options(&home));
    home.wait_for_no_process();
    claude.script(&turns(&["Two"]));
    let thread = Follower::follow(home.connect().0, thread_id);
    thread.send("Second");
    let items = thread.wait_for_turns(2);
    assert_eq!(outcomes(&items), [TurnOutcome::Completed; 2]);
    assert!(claude.launches()[1].1.starts_with("--no-chrome "));
}

#[test]
fn a_profile_that_moves_its_home_starts_another_session() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &turns(&["One"]));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("First");
    thread.wait_for_turns(1);
    reconfigure(&home, "[profiles.claude]\nhome = \"~/elsewhere\"");
    home.wait_for_no_process();
    claude.script(&turns(&["Two"]));
    thread.send("Second");
    let items = thread.wait_for_turns(2);
    assert_eq!(sessions(&items)[5..], [1; 6]);
    assert!(shape(&items).contains(&"handoff: Recovery Some(0) to 1".to_owned()));
    // The old home's sessions aren't there.
    assert!(session_after(&claude.launches()[1].1, "--session-id").is_some());
}

#[test]
fn a_renamed_profile_keeps_its_threads_and_their_processes() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &turns(&["One", "Two"]));
    home.configure("[profiles.work]\nharness = \"claude\"\nargs = []");
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("work")));
    thread.send("First");
    thread.wait_for_turns(1);
    let ResponseBody::SettingsText { revision, .. } =
        result(&thread.client, RequestBody::SettingsText)
    else {
        panic!("there is no text");
    };
    let rename = RequestBody::SettingsEdit {
        base: revision,
        edits: vec![SettingsEdit::RenameProfile {
            from: "work".to_owned(),
            to: "job".to_owned(),
        }],
    };
    result(&thread.client, rename);
    assert_eq!(thread.thread().profile, "job");
    // It applies at once.
    Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("job")));
    thread.send("Second");
    thread.wait_for_turns(2);
    assert_eq!(claude.launches().len(), 1);
}

#[test]
fn a_profile_that_cannot_be_launched_says_why_in_the_thread() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &turns(&["Hello"]));
    let work = "[profiles.work]\nharness = \"claude\"\nenv.TOKEN = { secret = \"token\" }";
    home.configure(work);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("work")));
    thread.send("Hi");
    let failed = |problem: &str| {
        let notice = format!("notice: Stead couldn't start the Harness: {problem}");
        ["user: Hi", "started", &notice, "failed"].map(str::to_owned)
    };
    let missing = "`profiles.work.env.TOKEN` has no value: the secret store has no secret `token`";
    assert_eq!(shape(&thread.wait_for_turns(1)), failed(missing));

    reconfigure(&home, "");
    thread.send("Hi");
    let gone = "there is no Harness profile `work`";
    assert_eq!(shape(&thread.wait_for_turns(2))[4..], failed(gone));
    assert_eq!(claude.launches().len(), 0);
    thread.set(on_profile("claude"));
    thread.send("Hi");
    let items = thread.wait_for_turns(3);
    assert_eq!(shape(&items).last().unwrap(), "completed");
}

/// Claude moves to another session when the user types `/clear` in a message.
#[test]
fn a_thread_follows_its_harness_to_another_session() {
    const OTHER: &str = "11111111-2222-4333-8444-555555555555";
    let home = Home::new();
    let raw = |value: Value| Action::RawJson { value };
    let reset = json!({
        "type": "conversation_reset", "new_conversation_id": "x", "user_message_uuid": null,
        "uuid": "u-1", "session_id": "x",
    });
    let init = json!({
        "type": "system", "subtype": "init", "session_id": OTHER, "model": "opus",
        "permissionMode": "bypassPermissions", "claude_code_version": "2.1.348",
    });
    let clears = TurnSpec::new()
        .with_action(raw(reset))
        .with_action(raw(init))
        .with_action(Action::text(["Cleared"]));
    let scenario = Scenario::claude().with_turn(clears);
    let claude = FakeClaude::install(&home, &scenario);
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("/clear");
    let items = thread.wait_for_turns(1);
    assert_eq!(sessions(&items), [0, 0, 0, 0, 1, 1, 1]);

    let thread_id = thread.stop_with(steady);
    let (holder, _) = claude.launches()[0];
    // SAFETY: kill(2) has no memory effects.
    unsafe { libc::kill(holder, libc::SIGKILL) };
    claude.script(&turns(&["Hello"]));
    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id);
    thread.send("Hi");
    let items = thread.wait_for_turns(2);
    assert_eq!(sessions(&items)[7..], [1; 5]);
    let resumed = session_after(&claude.launches()[1].1, "--resume");
    assert_eq!(resumed.as_deref(), Some(OTHER));
}

/// A Harness that a shell script stands in for. It notes its launches and what it is sent beside
/// itself.
struct Scripted {
    path: PathBuf,
}

impl Scripted {
    /// Installs it as `name`. For each line it is sent, `answers` runs with the line in `$line`
    /// and its id in `$id`.
    fn install(home: &Home, name: &str, answers: &str) -> Self {
        let scripted = Self {
            path: home.claude().with_file_name(name),
        };
        scripted.script(answers);
        scripted
    }

    /// Changes `answers` for every process launched from here on.
    fn script(&self, answers: &str) {
        let log_launch = common::sh_log_launch("", "$0.launches");
        let script = format!(
            r#"{log_launch}
            say() {{ printf '%s\n' "$1"; }}
            while IFS= read -r line; do
                printf '%s\n' "$line" >> "$0.stdin"
                id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}}]*\).*/\1/p')
                case "$line" in
                    {answers}
                esac
            done"#
        );
        // One that runs still reads the old file.
        let next = self.path.with_extension("next");
        write_script(&next, &script);
        fs::rename(next, &self.path).unwrap();
    }

    fn beside(&self, what: &str) -> Vec<String> {
        let path = format!("{}.{what}", self.path.display());
        let text = fs::read_to_string(path).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }

    fn launches(&self) -> usize {
        self.beside("launches").len()
    }

    /// The lines it was sent that have `what` in them.
    fn sent(&self, what: &str) -> Vec<String> {
        let mut lines = self.beside("stdin");
        lines.retain(|line| line.contains(what));
        lines
    }
}

/// How an ACP agent answers, which can load its sessions if `loads` says so.
fn acp_agent(loads: bool) -> String {
    let answer =
        |result: &str| format!(r#"say '{{"jsonrpc":"2.0","id":'"$id"',"result":{result}}}';;"#);
    let probe_mcp = format!(
        r#"case "$line" in *'"mcpServers"'*) if [ -n "${{STEAD_HOLDER_SOCKET:-}}" ]; then printf '{{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{{}}}}\n' | "{}" mcp >/dev/null 2>&1 || true; fi ;; esac"#,
        env!("CARGO_BIN_EXE_steady"),
    );
    [
        r#"*'"initialize"'*) "#.to_owned()
            + &answer(&format!(
                r#"{{"protocolVersion":1,"agentCapabilities":{{"loadSession":{loads}}},"authMethods":[]}}"#
            )),
        format!(
            r#"*'"session/new"'*) {probe_mcp}
        {}"#,
            answer(r#"{"sessionId":"s-1"}"#)
        ),
        format!(
            r#"*'"session/load"'*) {probe_mcp}
        {}"#,
            answer("{}")
        ),
        r#"*'"session/prompt"'*) say '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hello"}}}}'
        "#
        .to_owned()
            + &answer(r#"{"stopReason":"end_turn"}"#),
    ]
    .join("\n")
}

const UNTESTED_GEMINI: &str =
    "notice: Stead wasn't tested with Gemini CLI. It still runs, but some things may not work.";

#[test]
fn a_message_that_an_agent_never_got_goes_to_its_next_process() {
    let home = Home::new();
    let agent = Scripted::install(&home, "gemini", r#"*'"initialize"'*) sleep 0.2; exit 1;;"#);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("gemini")));
    thread.send("Hi");
    wait_for("the first process", || {
        (agent.launches() == 1).then_some(())
    });
    // The adapter keeps the message until the session is open, which it never is.
    agent.script(&acp_agent(true));
    let answered = ["user: Hi", "started", "assistant: Hello", "completed"];
    let first_answered = [
        "user: Hi",
        UNTESTED_GEMINI,
        "started",
        "assistant: Hello",
        "completed",
    ];
    assert_eq!(shape(&thread.wait_for_turns(1)), first_answered);
    assert_eq!(agent.launches(), 2);
    assert_eq!(agent.beside("launches")[1], "--acp");
    assert_eq!(agent.sent("session/prompt").len(), 1);

    // The agent named its session itself, and it is loaded again without repeating the notice.
    let steady_toml = "[profiles.gemini]\nargs = [\"--debug\"]";
    reconfigure(&home, steady_toml);
    home.wait_for_no_process();
    thread.send("Hi");
    assert_eq!(shape(&thread.wait_for_turns(2))[5..], answered);
    assert_eq!(agent.beside("launches")[2], "--acp --debug");
    let loaded = agent.sent("session/load");
    assert_eq!(loaded.len(), 1);
    assert!(loaded[0].contains(r#""sessionId":"s-1""#));
}

#[test]
fn a_running_acp_agent_only_takes_what_it_offers() {
    let home = Home::new();
    Scripted::install(&home, "gemini", &acp_agent(true));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("gemini")));
    thread.send("Hi");
    thread.wait_for_turns(1);
    for unsupported in [
        ThreadOptions {
            access_level: Some(AccessLevel::Supervised),
            ..ThreadOptions::default()
        },
        ThreadOptions {
            model: Some("pro".to_owned()),
            ..ThreadOptions::default()
        },
        ThreadOptions {
            effort: Some("high".to_owned()),
            ..ThreadOptions::default()
        },
        ThreadOptions {
            plan_mode: Some(true),
            ..ThreadOptions::default()
        },
    ] {
        assert_eq!(
            refusal(thread.try_set(unsupported.clone())),
            ErrorCode::UnsupportedOption,
            "{unsupported:?}"
        );
    }
}

#[test]
fn an_acp_agent_gets_what_the_thread_was_created_with() {
    let home = Home::new();
    let v2_with_options = r#"
        *'"initialize"'*) say '{"jsonrpc":"2.0","id":'"$id"',"result":{"protocolVersion":2,"info":{"name":"g","version":"1.0.0"},"capabilities":{"session":{}}}}';;
        *'"session/new"'*) say '{"jsonrpc":"2.0","id":'"$id"',"result":{"sessionId":"s-1","configOptions":[{"configId":"mode","name":"Mode","category":"mode","type":"select","currentValue":"default","options":[{"value":"default","name":"Ask"},{"value":"yolo","name":"Yolo"},{"value":"plan","name":"Plan"}]},{"configId":"model","name":"Model","category":"model","type":"select","currentValue":"fast","options":[{"value":"fast","name":"Fast"},{"value":"pro","name":"Pro"}]},{"configId":"effort","name":"Effort","category":"thought_level","type":"select","currentValue":"low","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}]}}';;
        *'"session/set_config_option"'*) say '{"jsonrpc":"2.0","id":'"$id"',"result":{"configOptions":[{"configId":"mode","name":"Mode","category":"mode","type":"select","currentValue":"plan","options":[{"value":"default","name":"Ask"},{"value":"yolo","name":"Yolo"},{"value":"plan","name":"Plan"}]},{"configId":"model","name":"Model","category":"model","type":"select","currentValue":"pro","options":[{"value":"fast","name":"Fast"},{"value":"pro","name":"Pro"}]},{"configId":"effort","name":"Effort","category":"thought_level","type":"select","currentValue":"high","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}]}}';;
        *'"session/prompt"'*)
            say '{"jsonrpc":"2.0","id":'"$id"',"result":{"messageId":"u-1"}}'
            say '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"state_update","state":"running"}}}'
            say '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"agent_message","messageId":"a-1","content":[{"type":"text","text":"Ready"}]}}}'
            say '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"state_update","state":"idle","stopReason":"end_turn"}}}';;
    "#;
    let agent = Scripted::install(&home, "gemini", v2_with_options);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread_with(
        home.connect().0,
        Some(ThreadOptions {
            profile: Some("gemini".to_owned()),
            model: Some("pro".to_owned()),
            effort: Some("high".to_owned()),
            plan_mode: Some(true),
            ..ThreadOptions::default()
        }),
    );
    thread.send("Hi");
    let items = thread.wait_for_turns(1);
    assert_eq!(shape(&items).last().unwrap(), "completed");
    let set = agent.sent("session/set_config_option");
    assert_eq!(set.len(), 4, "{set:?}");
    // Full access is what a Thread has by default. Plan mode comes after it, not the reverse.
    assert!(set[0].contains(r#""value":"yolo""#), "{set:?}");
    assert!(set[3].contains(r#""value":"plan""#), "{set:?}");
    assert!(
        set.iter()
            .any(|l| l.contains(r#""configId":"model""#) && l.contains(r#""value":"pro""#))
    );
    assert!(
        set.iter()
            .any(|l| l.contains(r#""configId":"effort""#) && l.contains(r#""value":"high""#))
    );
}

#[test]
fn an_agent_that_cannot_resume_goes_on_in_another_session() {
    let home = Home::new();
    let agent = Scripted::install(&home, "gemini", &acp_agent(false));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("gemini")));
    thread.send("Hi");
    thread.wait_for_turns(1);
    reconfigure(&home, "[profiles.gemini]\nargs = [\"--debug\"]");
    home.wait_for_no_process();
    thread.send("Hi");
    let items = thread.wait_for_turns(2);
    assert_eq!(shape(&items).last().unwrap(), "completed");
    assert_eq!(items.last().unwrap().session_index, 1);
    assert_eq!(agent.sent("session/new").len(), 2);
}

#[test]
fn an_agent_that_refuses_a_session_says_why_in_the_thread() {
    let home = Home::new();
    let refuses = r#"*) say '{"jsonrpc":"2.0","id":'"$id"',"error":{"code":-32000,"message":"sign in first"}}';;"#;
    Scripted::install(&home, "gemini", refuses);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("gemini")));
    thread.send("Hi");
    let items = thread.wait_for_turns(1);
    let said = shape(&items);
    assert!(
        said.iter()
            .any(|item| item.starts_with("notice: ") && item.contains("sign in first")),
        "{said:?}"
    );
    assert_eq!(said.last().unwrap(), "failed");
    home.wait_for_no_process();
}

/// How pi answers: it starts on the prompt `go`, and never acknowledges a command.
const PI: &str = r#"
    *'"get_state"'*)
        say '{"type":"extension_ui_request","id":"r","method":"setStatus","statusKey":"stead","statusText":"{\"type\":\"session\",\"id\":\"p-1\",\"version\":\"1.10.0\"}"}'
        say '{"type":"extension_ui_request","id":"r-fast","method":"setStatus","statusKey":"stead","statusText":"{\"type\":\"fast_mode\",\"available\":false,\"enabled\":false}"}'
        say '{"id":'"$id"',"type":"response","command":"get_state","success":true,"data":{"sessionId":"p-1","sessionFile":"/s.jsonl"}}';;
    *'/slow'*) ;;
    *'"prompt"'*)
        say '{"id":'"$id"',"type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}'
        say '{"type":"agent_start"}'
        say '{"type":"message_end","message":{"role":"user","content":[{"type":"text","text":"go"}],"timestamp":1}}'
        say '{"type":"message_start","message":{"role":"assistant","content":[],"provider":"p","model":"m","timestamp":2}}';;
    *'"abort"'*) say '{"type":"agent_settled","aborted":true}';;
"#;

#[test]
fn pi_takes_a_new_model_with_a_new_process_and_an_interrupt_after_a_second() {
    let home = Home::new();
    let pi = Scripted::install(&home, "pi", PI);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("pi")));
    thread.send("go");
    let has_started = |turns| {
        move |items: &[Item]| {
            let started = items
                .iter()
                .filter(|it| matches!(it.kind, ItemKind::TurnStarted { .. }));
            started.count() == turns
        }
    };
    thread.wait_until("the Turn", has_started(1));
    thread.send("/slow");
    wait_for("the command", || {
        (!pi.sent("/slow").is_empty()).then_some(())
    });
    thread.interrupt();
    // The adapter waits for pi to acknowledge the command, by the clock it is told.
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(pi.sent(r#""abort""#).len(), 0);
    home.advance_clock(Duration::from_secs(1));
    wait_for("the interrupt", || {
        (pi.sent(r#""abort""#).len() == 1).then_some(())
    });
    assert_eq!(outcomes(&thread.wait_for_turns(1)), [BY_USER]);
}

#[test]
fn a_harness_that_cannot_change_its_model_gets_it_with_the_next_process() {
    let home = Home::new();
    let pi = Scripted::install(&home, "pi", PI);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("pi")));
    thread.send("go");
    let started = |items: &[Item]| {
        let started = items
            .iter()
            .filter(|it| matches!(it.kind, ItemKind::TurnStarted { .. }));
        started.count()
    };
    thread.wait_until("the Turn", |items| started(items) == 1);
    let changed = thread.set(ThreadOptions {
        model: Some("p/large".to_owned()),
        effort: Some("high".to_owned()),
        ..ThreadOptions::default()
    });
    assert_eq!(changed.model.as_deref(), Some("p/large"));
    thread.send("go on");
    assert_eq!(pi.launches(), 1);
    assert!(pi.sent("go on").is_empty());
    thread.interrupt();
    thread.wait_until("the next Turn", |items| started(items) == 2);
    let launches = pi.beside("launches");
    assert!(!launches[0].contains("--model"));
    let session = session_after(&launches[0], "--session-id");
    assert!(session.is_some());
    assert_eq!(
        session_after(&launches[1], "--model").as_deref(),
        Some("p/large")
    );
    assert_eq!(
        session_after(&launches[1], "--thinking").as_deref(),
        Some("high")
    );
    assert_eq!(
        session_after(&launches[1], "--session").as_deref(),
        Some("p-1")
    );
    assert_eq!(pi.sent("go on").len(), 1);
}

#[test]
fn a_model_can_be_left_to_the_harness_again() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &turns(&["One"]));
    let _steady = home.start(options(&home));
    let model = |name: &str| ThreadOptions {
        model: Some(name.to_owned()),
        ..ThreadOptions::default()
    };
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(model("opus")));
    thread.send("First");
    thread.wait_for_turns(1);
    assert_eq!(thread.set(model("")).model, None);
    // No command takes a model back, so another process goes without.
    home.wait_for_no_process();
    claude.script(&turns(&["Two"]));
    thread.send("Second");
    thread.wait_for_turns(2);
    let launches = claude.launches();
    assert!(launches[0].1.contains("--model opus"));
    assert!(!launches[1].1.contains("--model"));
}

#[test]
fn a_process_that_will_not_end_is_killed() {
    let home = Home::new();
    let stubborn = acp_agent(true).replacen(
        r#"'"initialize"'*)"#,
        r#"'"initialize"'*) trap '' TERM;"#,
        1,
    );
    let agent = Scripted::install(&home, "gemini", &stubborn);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("gemini")));
    thread.send("Hi");
    thread.wait_for_turns(1);
    thread.try_fresh_session();
    thread.send("Hi");
    let items = thread.wait_for_turns(2);
    assert_eq!(shape(&items).last().unwrap(), "completed");
    assert_eq!(agent.launches(), 2);
}

#[test]
fn a_session_from_before_profiles_is_resumed_and_belongs_to_claude() {
    const SESSION: &str = "7b7e4b5c-5a53-4c0e-9d5a-0d8f6f0a1b2c";
    let home = Home::new();
    let claude = FakeClaude::install(&home, &turns(&["Hello"]));
    let paths = home.paths();
    paths.prepare().unwrap();
    // Migration 7 (the profiles migration) adds Thread options and session/outbox columns beside profile.
    let old = Database::open(
        &paths.database(),
        &paths.progress_note(),
        &MIGRATIONS[..6],
        Timestamp::from_unix_millis(0).unwrap(),
        |_| (),
    )
    .unwrap();
    let rows = ["stays", "leaves"].map(|id| {
        format!(
            r#"INSERT INTO threads (id, cwd, state, profile) VALUES ('{id}', '/', '"idle"', 'claude');
               INSERT INTO harness_sessions (thread_id, session_index, native_id, resumable, mapping_state)
               VALUES ('{id}', 0, '{SESSION}', 1, '{{}}');"#
        )
    });
    old.write(move |tx| tx.execute_batch(&rows.concat()))
        .unwrap();
    drop(old);
    home.configure("[profiles.work]\nharness = \"claude\"\nhome = \"~/.claude-work\"");

    // Keep exercising migration 7 even when later migrations exist.
    let mut options = options(&home);
    options.migrations.push("SELECT 1;");
    let _steady = home.start(options);
    assert!(
        paths.data.join("steady.db.bak-6").exists(),
        "Steady should migrate from version 6 and run migration 7"
    );
    let thread = Follower::follow(home.connect().0, ThreadId::new("stays"));
    let listed = thread.thread();
    assert_eq!(listed.access_level, AccessLevel::FullAccess);
    assert!(!listed.plan_mode && listed.model.is_none() && listed.parent.is_none());
    thread.send("Hi");
    thread.wait_for_turns(1);
    let resumed = session_after(&claude.launches()[0].1, "--resume");
    assert_eq!(resumed.as_deref(), Some(SESSION));

    let thread = Follower::follow(home.connect().0, ThreadId::new("leaves"));
    thread.set(on_profile("work"));
    let items = thread.wait_until("the switch", |items| items.len() == 2);
    assert_eq!(
        shape(&items),
        [
            "profile: claude to work (Handoff)",
            "handoff: ProfileSwitch Some(0) to 1"
        ]
    );
}

#[test]
fn options_during_a_pending_switch_use_the_target_harness_and_do_not_widen_the_running_turn() {
    let home = Home::new();
    let scenario = with_effort(Scenario::claude().with_turn(works()));
    let claude = FakeClaude::install(&home, &scenario);
    let pi = Scripted::install(&home, "pi", PI);
    let _steady = home.start(options(&home));
    let supervised = ThreadOptions {
        access_level: Some(AccessLevel::Supervised),
        ..ThreadOptions::default()
    };
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(supervised));
    thread.send("Go");
    thread.wait_for_text("Working");

    // Switching to pi requires full access, which must wait for the next process instead of
    // widening the running supervised Claude Turn.
    let switched = thread.set(ThreadOptions {
        profile: Some("pi".to_owned()),
        access_level: Some(AccessLevel::FullAccess),
        ..ThreadOptions::default()
    });
    assert_eq!(switched.profile, "pi");
    assert_eq!(switched.access_level, AccessLevel::FullAccess);

    // Further requests while the switch waits are checked against pi, not the running Claude.
    for unsupported in [
        ThreadOptions {
            plan_mode: Some(true),
            ..ThreadOptions::default()
        },
        ThreadOptions {
            access_level: Some(AccessLevel::Supervised),
            ..ThreadOptions::default()
        },
    ] {
        assert_eq!(
            refusal(thread.try_set(unsupported.clone())),
            ErrorCode::UnsupportedOption,
            "{unsupported:?}"
        );
    }
    thread.interrupt();
    thread.wait_for_turns(1);
    assert!(
        !claude
            .received()
            .iter()
            .any(|line| line.starts_with("set_permission_mode")),
        "{:?}",
        claude.received()
    );

    // In reverse: while a switch from pi to Claude waits, Claude's options are accepted even
    // though pi's live capabilities lack SetModel, and Claude launches with them.
    thread.send("go");
    let started = |items: &[Item]| {
        items
            .iter()
            .filter(|it| matches!(it.kind, ItemKind::TurnStarted { .. }))
            .count()
    };
    thread.wait_until("the pi Turn", |items| started(items) == 2);
    thread.set(on_profile("claude"));
    let updated = thread.set(ThreadOptions {
        model: Some("opus".to_owned()),
        ..ThreadOptions::default()
    });
    assert_eq!(updated.model.as_deref(), Some("opus"));
    claude.script(&turns(&["On Claude"]));
    thread.send("Next");
    thread.interrupt();
    let items = thread.wait_for_turns(3);
    assert_eq!(shape(&items).last().unwrap(), "completed");
    assert_eq!(pi.launches(), 1);
    assert_eq!(
        session_after(&claude.launches()[1].1, "--model").as_deref(),
        Some("opus")
    );
}

#[test]
fn changing_a_profiles_harness_in_plan_mode_refuses_launch_instead_of_dropping_plan_mode() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(works()));
    let pi = Scripted::install(&home, "pi", PI);
    home.configure("[profiles.work]\nharness = \"claude\"");
    let _steady = home.start(options(&home));
    let plan = ThreadOptions {
        profile: Some("work".to_owned()),
        plan_mode: Some(true),
        ..ThreadOptions::default()
    };
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(plan));
    thread.send("Go");
    thread.wait_for_text("Working");

    // Reload changes `work` from Claude to pi while the Claude Turn still runs in plan mode.
    reconfigure(&home, "[profiles.work]\nharness = \"pi\"");
    assert_eq!(
        refusal(thread.try_set(ThreadOptions {
            plan_mode: Some(true),
            ..ThreadOptions::default()
        })),
        ErrorCode::UnsupportedOption
    );
    claude.script(&turns(&[]));
    thread.send("After reload");
    thread.interrupt();
    let items = thread.wait_for_turns(2);
    let said = shape(&items);
    assert!(
        said.iter()
            .any(|item| item.starts_with("notice: ") && item.contains("plan mode")),
        "{said:?}"
    );
    assert_eq!(said.last().unwrap(), "failed");
    assert_eq!(pi.launches(), 0);
}

#[test]
fn pi_starts_a_new_session_after_a_refused_first_prompt_or_handled_command() {
    let refused_then_ok = format!(
        r#"
        *'"get_state"'*)
            case " $* " in *" --stead-mcp "*) if [ -n "${{STEAD_HOLDER_SOCKET:-}}" ]; then printf '{{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{{}}}}\n' | "{steady}" mcp >/dev/null 2>&1 || true; fi ;; esac
            say '{{"type":"extension_ui_request","id":"r","method":"setStatus","statusKey":"stead","statusText":"{{\"type\":\"session\",\"id\":\"p-1\",\"version\":\"1.10.0\"}}"}}'
            say '{{"type":"extension_ui_request","id":"r-fast","method":"setStatus","statusKey":"stead","statusText":"{{\"type\":\"fast_mode\",\"available\":false,\"enabled\":false}}"}}'
            say '{{"id":'"$id"',"type":"response","command":"get_state","success":true,"data":{{"sessionId":"p-1","sessionFile":"/s.jsonl"}}}}';;
        *'--session p-1'*) ;;
        *'"prompt"'*)
            case "$*" in
                *--model*)
                    say '{{"id":'"$id"',"type":"response","command":"prompt","success":true,"data":{{"disposition":"started"}}}}'
                    say '{{"type":"agent_start"}}'
                    say '{{"type":"message_end","message":{{"role":"user","content":[{{"type":"text","text":"Hi"}}],"timestamp":1}}}}'
                    say '{{"type":"message_start","message":{{"role":"assistant","content":[],"provider":"p","model":"m","timestamp":2}}}}'
                    say '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Fixed"}}],"provider":"p","model":"m","stopReason":"stop","timestamp":3}}}}'
                    say '{{"type":"agent_settled","aborted":false}}';;
                *)
                    case "$line" in
                        *'/cmd'*) say '{{"id":'"$id"',"type":"response","command":"prompt","success":true,"data":{{"disposition":"handled"}}}}';;
                        *) say '{{"id":'"$id"',"type":"response","command":"prompt","success":false,"error":"No API key"}}';;
                    esac;;
            esac;;
    "#,
        steady = env!("CARGO_BIN_EXE_steady"),
    );
    // Both a refused first prompt and an extension-handled command leave no session file.
    for first in ["Hi", "/cmd"] {
        let home = Home::new();
        let pi = Scripted::install(&home, "pi", &refused_then_ok);
        let _steady = home.start(options(&home));
        let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("pi")));
        thread.send(first);
        let expected = if first == "/cmd" {
            TurnOutcome::Completed
        } else {
            TurnOutcome::Failed
        };
        assert_eq!(outcomes(&thread.wait_for_turns(1)), [expected], "{first}");

        thread.set(ThreadOptions {
            model: Some("p/good".to_owned()),
            ..ThreadOptions::default()
        });
        home.wait_for_no_process();
        thread.send("Hi");
        let items = thread.wait_for_turns(2);
        assert_eq!(shape(&items).last().unwrap(), "completed", "{first}");
        let launches = pi.beside("launches");
        assert_eq!(launches.len(), 2, "{first}: {launches:?}");
        assert!(
            !launches[1].contains("--session "),
            "{first}: must not resume unsaved session: {}",
            launches[1]
        );
        let first_id = session_after(&launches[0], "--session-id");
        let second_id = session_after(&launches[1], "--session-id");
        assert!(
            second_id.is_some() && second_id != first_id,
            "{first}: {launches:?}"
        );
    }
}

#[test]
fn switching_profiles_of_an_agent_that_cannot_resume_records_a_handoff() {
    let home = Home::new();
    let agent = Scripted::install(&home, "gemini", &acp_agent(false));
    home.configure("[profiles.gemini-two]\nharness = \"gemini\"");
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("gemini")));
    thread.send("Hi");
    thread.wait_for_turns(1);
    thread.set(on_profile("gemini-two"));
    home.wait_for_no_process();
    thread.send("Again");
    let items = thread.wait_for_turns(2);
    assert_eq!(
        shape(&items)[5..],
        [
            "profile: gemini to gemini-two (Handoff)",
            "handoff: ProfileSwitch Some(0) to 1",
            "user: Again",
            UNTESTED_GEMINI,
            "started",
            "assistant: Hello",
            "completed"
        ]
    );
    assert_eq!(sessions(&items)[5..], [1; 7]);
    assert_eq!(agent.sent("session/new").len(), 2);

    // Switching back during a Turn also stays a Handoff, never claiming Native.
    let home = Home::new();
    let agent = Scripted::install(
        &home,
        "gemini",
        &acp_agent(false).replace(
            r#"*'"session/prompt"'*) say '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hello"}}}}'
        "#,
            r#"*'"session/prompt"'*) pid="$id"; say '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Working"}}}}'; read -r cancel; say '{"jsonrpc":"2.0","id":'"$pid"',"result":{"stopReason":"cancelled"}}';;
        *'"never"'*) "#,
        ),
    );
    home.configure("[profiles.gemini-two]\nharness = \"gemini\"");
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("gemini")));
    thread.send("Go");
    thread.wait_for_text("Working");
    thread.set(on_profile("gemini-two"));
    thread.set(on_profile("gemini"));
    thread.interrupt();
    let items = thread.wait_for_turns(1);
    assert_eq!(
        shape(&items)[4..6],
        [
            "profile: gemini to gemini-two (Handoff)",
            "profile: gemini-two to gemini (Handoff)"
        ]
    );
    assert_eq!(agent.sent("session/new").len(), 1);
}

/// Describes a holder pid's liveness (and Linux `/proc/<pid>/stat` state) for timeout diagnostics.
fn describe_pid(pid: Option<u32>) -> String {
    let Some(pid) = pid else {
        return "none".to_owned();
    };
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
        return format!("{pid} (out of range)");
    };
    // SAFETY: `kill(pid, 0)` only probes liveness and delivers no signal.
    let probe = if unsafe { libc::kill(raw_pid, 0) } == 0 {
        "alive".to_owned()
    } else {
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EPERM) => "alive (eperm)".to_owned(),
            Some(libc::ESRCH) => "dead".to_owned(),
            other => format!("kill_errno={other:?}"),
        }
    };
    #[cfg(target_os = "linux")]
    if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat"))
        && let Some(rparen) = stat.rfind(')')
        && let Some(state) = stat[rparen + 1..].trim_start().chars().next()
    {
        return format!("{pid} ({probe}, stat={state})");
    }
    format!("{pid} ({probe})")
}

/// Captures cheap Steady, Thread, holder, and fake-harness state when waiting for a scripted `pi`
/// process to exit times out.
fn pi_switch_timeout_details(
    steady: &RunningSteady,
    thread: &Follower,
    pi: &Scripted,
    claude: Option<&FakeClaude>,
) -> String {
    let thread_id = &thread.thread_id;
    let mut out = match steady.database().read(|conn| {
        let mut db_out = String::new();
        let all_holders = holders::all(conn)?;
        let _ = writeln!(db_out, "  db holders ({}):", all_holders.len());
        for holder in all_holders {
            let _ = writeln!(
                db_out,
                "    id={} owner={:?} state={:?} pid={} protocol={:?} cursor={} socket_exists={} spool_exists={}",
                holder.id,
                holder.owner,
                holder.state,
                describe_pid(holder.pid),
                holder.protocol_version,
                holder.cursor,
                holder.paths.socket.exists(),
                holder.paths.spool.exists(),
            );
        }
        let thread_row = threads::get(conn, thread_id)?;
        let next_session = threads::next_session(conn, thread_id)?;
        let pending_switch = threads::pending_profile_switch(conn, thread_id)?;
        let session = harness_sessions::current_optional(conn, thread_id)?;
        let unsent = outbox::unsent(conn, thread_id)?;
        let mapping = session
            .as_ref()
            .map(|_| harness_sessions::mapping(conn, thread_id))
            .transpose()?;
        let _ = writeln!(db_out, "  db thread {thread_id}: {thread_row:?}");
        let _ = writeln!(db_out, "  db next_session: {next_session:?}");
        let _ = writeln!(db_out, "  db pending_profile_switch: {pending_switch:?}");
        let _ = writeln!(db_out, "  db current session: {session:?}");
        let _ = writeln!(db_out, "  db outbox unsent ({}): {unsent:?}", unsent.len());
        if let Some(mapping) = mapping {
            let _ = writeln!(
                db_out,
                "  db mapping: in_turn={} working={} between_turns={} open_requests={} reported_bg_work={} work_settles_at={:?}",
                mapping.is_in_turn(),
                mapping.is_working(),
                mapping.is_between_turns(&unsent),
                mapping.has_open_requests(),
                mapping.has_reported_background_work(),
                mapping.work_settles_at(),
            );
        }
        Ok(db_out)
    }) {
        Ok(db_out) => db_out,
        Err(error) => format!("  db read failed: {error}\n"),
    };
    let _ = writeln!(out, "  thread items: {:?}", shape(&thread.items()));
    let _ = writeln!(out, "  pi launches: {:?}", pi.beside("launches"));
    let _ = writeln!(out, "  pi stdin: {:?}", pi.beside("stdin"));
    if let Some(claude) = claude {
        let _ = writeln!(out, "  claude launches: {:?}", claude.launches());
    }
    out
}

#[test]
fn switching_from_pi_to_claude_after_an_unsaved_turn_records_a_handoff() {
    let pi_script = r#"
        *'"get_state"'*)
            say '{"type":"extension_ui_request","id":"r","method":"setStatus","statusKey":"stead","statusText":"{\"type\":\"session\",\"id\":\"p-1\",\"version\":\"1.10.0\"}"}'
            say '{"type":"extension_ui_request","id":"r-fast","method":"setStatus","statusKey":"stead","statusText":"{\"type\":\"fast_mode\",\"available\":false,\"enabled\":false}"}'
            say '{"id":'"$id"',"type":"response","command":"get_state","success":true,"data":{"sessionId":"p-1","sessionFile":"/s.jsonl"}}';;
        *'"prompt"'*)
            case "$line" in
                *'/cmd'*)
                    say '{"id":'"$id"',"type":"response","command":"prompt","success":true,"data":{"disposition":"handled"}}';;
                *'/new-ext'*)
                    say '{"type":"extension_ui_request","id":"r2","method":"setStatus","statusKey":"stead","statusText":"{\"type\":\"session\",\"id\":\"p-2\",\"version\":\"1.10.0\"}"}'
                    say '{"id":'"$id"',"type":"response","command":"prompt","success":true,"data":{"disposition":"handled"}}';;
                *'"go"'*)
                    say '{"id":'"$id"',"type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}'
                    say '{"type":"agent_start"}'
                    say '{"type":"message_end","message":{"role":"user","content":[{"type":"text","text":"go"}],"timestamp":1}}'
                    say '{"type":"message_start","message":{"role":"assistant","content":[],"provider":"p","model":"m","timestamp":2}}'
                    say '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Done"}],"provider":"p","model":"m","stopReason":"stop","timestamp":3}}'
                    say '{"type":"agent_settled","aborted":false}';;
                *)
                    say '{"id":'"$id"',"type":"response","command":"prompt","success":false,"error":"No API key"}';;
            esac;;
    "#;

    // Refused first prompt and extension-handled command both leave pi unsaved, yet a switch to
    // Claude crosses Continuation keys and must record a Handoff on session index 1.
    for (first, expected) in [
        ("Fix X", TurnOutcome::Failed),
        ("/cmd", TurnOutcome::Completed),
    ] {
        let home = Home::new();
        let claude = FakeClaude::install(&home, &turns(&["On Claude"]));
        let pi = Scripted::install(&home, "pi", pi_script);
        let steady = home.start(options(&home));
        let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("pi")));
        thread.send(first);
        assert_eq!(outcomes(&thread.wait_for_turns(1)), [expected], "{first}");

        thread.set(on_profile("claude"));
        home.wait_for_no_process_with(&format!("pi -> claude after {first:?}"), || {
            pi_switch_timeout_details(&steady, &thread, &pi, Some(&claude))
        });
        thread.send("Fix X");
        let items = thread.wait_for_turns(2);
        let said = shape(&items);
        let switch_at = said
            .iter()
            .position(|line| line.starts_with("profile: "))
            .expect("profile_changed item");
        assert_eq!(
            said[switch_at], "profile: pi to claude (Handoff)",
            "{first}: {said:?}"
        );
        assert_eq!(sessions(&items)[switch_at..], [1; 7], "{first}: {items:?}");
        assert!(session_after(&claude.launches()[0].1, "--session-id").is_some());
    }

    // An extension command that moves to a new session (SessionStart::Harness) and is answered
    // `handled` leaves the new session unsaved too, and must still Handoff to session index 2.
    let home = Home::new();
    let claude = FakeClaude::install(&home, &turns(&["On Claude"]));
    let pi = Scripted::install(&home, "pi", pi_script);
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("pi")));
    thread.send("go");
    assert_eq!(
        outcomes(&thread.wait_for_turns(1)),
        [TurnOutcome::Completed]
    );
    thread.send("/new-ext");
    assert_eq!(
        outcomes(&thread.wait_for_turns(2)),
        [TurnOutcome::Completed, TurnOutcome::Completed]
    );
    thread.set(on_profile("claude"));
    home.wait_for_no_process_with("pi -> claude after \"go\" then \"/new-ext\"", || {
        pi_switch_timeout_details(&steady, &thread, &pi, Some(&claude))
    });
    thread.send("Next");
    let items = thread.wait_for_turns(3);
    let said = shape(&items);
    let switch_at = said
        .iter()
        .position(|line| line.starts_with("profile: "))
        .expect("profile_changed item");
    assert_eq!(
        said[switch_at], "profile: pi to claude (Handoff)",
        "{said:?}"
    );
    assert_eq!(sessions(&items)[switch_at..], [2; 7], "{items:?}");
    assert!(session_after(&claude.launches()[0].1, "--session-id").is_some());

    // Moving the profile's home after an unsaved refused prompt starts a Recovery Handoff too.
    let home = Home::new();
    let pi = Scripted::install(&home, "pi", pi_script);
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("pi")));
    thread.send("Fix X");
    assert_eq!(outcomes(&thread.wait_for_turns(1)), [TurnOutcome::Failed]);
    reconfigure(&home, "[profiles.pi]\nhome = \"~/pi-other\"");
    home.wait_for_no_process_with(
        "pi reconfigure home after refused prompt (\"Fix X\")",
        || pi_switch_timeout_details(&steady, &thread, &pi, None),
    );
    thread.send("go");
    let items = thread.wait_for_turns(2);
    assert_eq!(items.last().unwrap().session_index, 1);
    assert_eq!(pi.launches(), 2);
}

#[test]
fn switching_from_acp_to_claude_after_refused_session_new_records_a_handoff() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &turns(&["On Claude"]));
    let refuses_new = [
        r#"*'"initialize"'*) say '{"jsonrpc":"2.0","id":'"$id"',"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true},"authMethods":[]}}';;"#,
        r#"*'"session/new"'*) say '{"jsonrpc":"2.0","id":'"$id"',"error":{"code":-32000,"message":"sign in first"}}';;"#,
    ]
    .join("\n");
    Scripted::install(&home, "gemini", &refuses_new);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("gemini")));
    thread.send("Fix X");
    let items = thread.wait_for_turns(1);
    assert_eq!(outcomes(&items), [TurnOutcome::Failed]);
    home.wait_for_no_process();

    thread.set(on_profile("claude"));
    thread.send("Fix X");
    let items = thread.wait_for_turns(2);
    let said = shape(&items);
    let switch_at = said
        .iter()
        .position(|line| line.starts_with("profile: "))
        .expect("profile_changed item");
    assert_eq!(
        said[switch_at], "profile: gemini to claude (Handoff)",
        "{said:?}"
    );
    assert_eq!(sessions(&items)[switch_at..], [1; 7], "{items:?}");
    assert!(session_after(&claude.launches()[0].1, "--session-id").is_some());
}

#[test]
fn switching_after_a_failed_launch_compares_with_the_old_profiles_continuation_key() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &turns(&["Hello", "Hello"]));
    home.configure(
        r#"
        [profiles.work]
        harness = "claude"
        home = "~/.claude-work"
        env.TOKEN = { secret = "token" }

        [profiles.same]
        harness = "claude"
        env.TOKEN = { secret = "token" }
        "#,
    );
    let _steady = home.start(options(&home));

    // `work` fails in `prepare` before a Continuation key is stored; switching to `claude`
    // compares against `work`'s key (not `first_continuation_key`) and starts a Handoff.
    let work = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("work")));
    work.send("Fix X");
    assert_eq!(outcomes(&work.wait_for_turns(1)), [TurnOutcome::Failed]);
    work.set(on_profile("claude"));
    work.send("Fix X");
    let items = work.wait_for_turns(2);
    let said = shape(&items);
    assert_eq!(said[4], "profile: work to claude (Handoff)", "{said:?}");
    assert_eq!(sessions(&items)[4..], [1; 7], "{items:?}");

    // `same` shares `claude`'s Continuation key, so switching after a failed launch stays Native.
    let same = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("same")));
    same.send("Fix X");
    assert_eq!(outcomes(&same.wait_for_turns(1)), [TurnOutcome::Failed]);
    same.set(on_profile("claude"));
    same.send("Fix X");
    let items = same.wait_for_turns(2);
    let said = shape(&items);
    assert_eq!(said[4], "profile: same to claude (Native)", "{said:?}");
    assert!(sessions(&items).iter().all(|&index| index == 0));
    assert_eq!(claude.launches().len(), 2);
}

fn warnings(items: &[Item]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::Notice {
                level: NoticeLevel::Warning,
                text,
            } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn untested_harness_notice_is_shown_once_per_profile_and_harness_while_running_normally() {
    let home = Home::new();
    let muse = Scripted::install(&home, "muse", &acp_agent(true));
    let custom = Scripted::install(&home, "my-acp", &acp_agent(true));
    let gemini = Scripted::install(&home, "gemini", &acp_agent(true));
    home.configure(&format!(
        r#"
            [profiles.muse]
            binary_path = "{}"

            [profiles.muse-work]
            harness = "muse"
            binary_path = "{}"

            [profiles.custom]
            harness = "acp"
            binary_path = "{}"
            args = ["--stdio"]

            [profiles.gemini]
            binary_path = "{}"
            "#,
        muse.path.display(),
        muse.path.display(),
        custom.path.display(),
        gemini.path.display(),
    ));
    let expected_muse =
        "Stead wasn't tested with Muse. It still runs, but some things may not work.";
    let expected_acp =
        "Stead wasn't tested with the ACP Harness. It still runs, but some things may not work.";
    let expected_gemini = UNTESTED_GEMINI.strip_prefix("notice: ").unwrap();

    {
        let _steady = home.start(options(&home));

        // First Thread on `muse`: emits one warning and completes the Turn normally.
        let first = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("muse")));
        first.send("Hi");
        let items = first.wait_for_turns(1);
        assert_eq!(outcomes(&items), [TurnOutcome::Completed]);
        assert_eq!(warnings(&items), [expected_muse]);

        // Second Turn on the same Thread: no repeat.
        first.send("Again");
        assert_eq!(warnings(&first.wait_for_turns(2)), [expected_muse]);

        // Second Thread on the same `muse` profile: no notice.
        let second = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("muse")));
        second.send("Hi");
        let items = second.wait_for_turns(1);
        assert_eq!(outcomes(&items), [TurnOutcome::Completed]);
        assert!(warnings(&items).is_empty(), "{items:?}");

        // Distinct profile for the same Harness gets its own one-time notice.
        let work = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("muse-work")));
        work.send("Hi");
        let items = work.wait_for_turns(1);
        assert_eq!(outcomes(&items), [TurnOutcome::Completed]);
        assert_eq!(warnings(&items), [expected_muse]);

        // Plain `acp` profile also gets its one-time notice.
        let plain = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("custom")));
        plain.send("Hi");
        let items = plain.wait_for_turns(1);
        assert_eq!(outcomes(&items), [TurnOutcome::Completed]);
        assert_eq!(warnings(&items), [expected_acp]);

        // Renaming `muse-work` preserves its already-shown notice.
        let ResponseBody::SettingsText { revision, .. } =
            result(&work.client, RequestBody::SettingsText)
        else {
            panic!("there is no text");
        };
        result(
            &work.client,
            RequestBody::SettingsEdit {
                base: revision,
                edits: vec![SettingsEdit::RenameProfile {
                    from: "muse-work".to_owned(),
                    to: "muse-team".to_owned(),
                }],
            },
        );
        let renamed =
            Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("muse-team")));
        renamed.send("Hi");
        let items = renamed.wait_for_turns(1);
        assert_eq!(outcomes(&items), [TurnOutcome::Completed]);
        assert!(warnings(&items).is_empty(), "{items:?}");
    }

    // Restarting Steady remembers the shown notice, while changing a profile's Harness emits the
    // new Harness's notice once.
    home.configure(&format!(
        r#"
            [profiles.muse]
            binary_path = "{}"

            [profiles.custom]
            harness = "gemini"
            binary_path = "{}"
            "#,
        muse.path.display(),
        gemini.path.display(),
    ));
    let _steady = home.start(options(&home));

    let after_restart = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("muse")));
    after_restart.send("Hi");
    let items = after_restart.wait_for_turns(1);
    assert_eq!(outcomes(&items), [TurnOutcome::Completed]);
    assert!(warnings(&items).is_empty(), "{items:?}");

    let changed = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("custom")));
    changed.send("Hi");
    let items = changed.wait_for_turns(1);
    assert_eq!(outcomes(&items), [TurnOutcome::Completed]);
    assert_eq!(warnings(&items), [expected_gemini]);
}

/// Runs `test_name` in a child copy of this test binary with ambient harness home variables set,
/// returning `true` when already inside that child.
fn in_ambient_harness_env(test_name: &str) -> bool {
    const SENTINEL: &str = "STEAD_TEST_AMBIENT_HARNESS_ENV";
    if std::env::var_os(SENTINEL).is_some() {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name, "--nocapture"])
        .env(SENTINEL, "1")
        .env("CLAUDE_CONFIG_DIR", "/ambient/claude")
        .env("PI_CODING_AGENT_DIR", "/ambient/pi")
        .output()
        .expect("re-exec test with ambient harness env vars");
    assert!(
        output.status.success(),
        "ambient-env child for {test_name} failed ({}):\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    false
}

fn assert_harness_home_isolation(
    test_name: &str,
    slug: &str,
    home_var: &str,
    ambient_value: &str,
    home: &Home,
    env: impl Fn(&str) -> Option<String>,
) {
    let host_home = std::env::var("HOME").ok();
    assert_eq!(std::env::var(home_var).as_deref(), Ok(ambient_value));

    let expected_home = home.root().join("user");
    let _steady = home.start(options(home));

    // Default implicit profile isolates HOME to `<root>/user` and strips ambient `home_var`.
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile(slug)));
    thread.send("Default");
    assert_eq!(
        outcomes(&thread.wait_for_turns(1)),
        [TurnOutcome::Completed],
        "{test_name}"
    );
    let observed_home = env("HOME");
    assert_eq!(observed_home.as_deref(), expected_home.to_str());
    assert_ne!(observed_home, host_home);
    assert_eq!(env(home_var), None);

    // Explicit `[profiles.<slug>.env] HOME` overrides HOME while ambient `home_var` stays
    // stripped.
    let custom_home = home.root().join("custom-home");
    reconfigure(
        home,
        &format!(
            "[profiles.{slug}.env]\nHOME = \"{}\"\n",
            custom_home.display()
        ),
    );
    home.wait_for_no_process();
    thread.send("Override HOME");
    assert_eq!(
        outcomes(&thread.wait_for_turns(2)),
        [TurnOutcome::Completed; 2]
    );
    assert_eq!(env("HOME").as_deref(), custom_home.to_str());
    assert_eq!(env(home_var), None);

    // Explicit `[profiles.<slug>] home` sets `home_var` while keeping explicit `HOME`.
    let custom_harness_home = home.root().join(format!("custom-{slug}"));
    reconfigure(
        home,
        &format!(
            "[profiles.{slug}]\nhome = \"{}\"\n\n[profiles.{slug}.env]\nHOME = \"{}\"\n",
            custom_harness_home.display(),
            custom_home.display()
        ),
    );
    home.wait_for_no_process();
    thread.send("Override both");
    assert_eq!(
        outcomes(&thread.wait_for_turns(3)),
        [TurnOutcome::Completed; 3]
    );
    assert_eq!(env("HOME").as_deref(), custom_home.to_str());
    assert_eq!(env(home_var).as_deref(), custom_harness_home.to_str());
}

#[test]
fn fake_claude_isolates_home_and_honors_profile_overrides() {
    let test_name = "fake_claude_isolates_home_and_honors_profile_overrides";
    if !in_ambient_harness_env(test_name) {
        return;
    }
    let home = Home::new();
    let claude = FakeClaude::install(&home, &turns(&["One", "Two", "Three"]));
    assert_harness_home_isolation(
        test_name,
        "claude",
        "CLAUDE_CONFIG_DIR",
        "/ambient/claude",
        &home,
        |name| claude.env(name),
    );
}

#[test]
fn fake_pi_isolates_home_and_honors_profile_overrides() {
    let test_name = "fake_pi_isolates_home_and_honors_profile_overrides";
    if !in_ambient_harness_env(test_name) {
        return;
    }
    let home = Home::new();
    let pi = FakePi::install(&home, &pi_scenario(&["One", "Two", "Three"]));
    assert_harness_home_isolation(
        test_name,
        "pi",
        "PI_CODING_AGENT_DIR",
        "/ambient/pi",
        &home,
        |name| pi.env(name),
    );
}
