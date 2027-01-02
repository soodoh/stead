//! Background work and running Subagents in `stead`'s TUI, against a fake Steady: the count, the
//! line above the composer, the list and Stop, the prompts before something would stop it, and the
//! rows for what Steady and the Harness do on their own.

mod common;

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::FakeSteady;
use common::open_thread::{
    CWD, Log, THREAD, a_thread, asked, assert_hides, assert_shows, click_on, completed, control,
    create, is_snapshot, read, set_status, started, text, type_text, user,
};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};
use stead_client::ClientEvent;
use stead_protocol::harness::{HarnessBinary, HarnessInfo, HarnessProfileInfo};
use stead_protocol::request::{
    ErrorCode, FreshSessionBackgroundWork, Outcome, ProfileSwitchTiming, RequestBody, RequestError,
    ResponseBody,
};
use stead_protocol::thread::{BackgroundWork, BackgroundWorkId, ThreadOptions};
use stead_protocol::thread_log::{SubagentId, ThreadId};

type Driver = AppDriver<SteadTui>;

/// What a Harness that reports Background work and can stop it says of itself.
const CLAUDE: &[&str] = &[
    "interrupt",
    "fresh_session",
    "stop_subagent",
    "stop_background_work",
];

fn command(id: &str, description: &str) -> Value {
    json!({
        "id": id,
        "kind": "command",
        "description": description,
        "started_at": "2026-12-24T11:58:55.000Z",
    })
}

fn reported(entries: &[Value]) -> Value {
    json!({ "type": "reported", "entries": entries })
}

fn two_running() -> Value {
    reported(&[
        command("bash_1", "npm run dev"),
        json!({ "id": "mon_1", "kind": "monitor", "description": "watch the logs" }),
    ])
}

/// An idle Thread whose record has also these fields.
fn put_thread(steady: &FakeSteady, extra: Value) {
    let mut record = json!({
        "cwd": CWD,
        "title": "Fix the build",
        "profile": "claude",
        "harness": "claude",
        "state": "idle",
        "project_id": "stead",
        "capabilities": CLAUDE,
        "updated_at": "2026-12-24T11:00:00.000Z",
    });
    let fields = extra.as_object().cloned().unwrap_or_default();
    record.as_object_mut().unwrap().extend(fields);
    steady.upsert_index_record("thread", THREAD, record);
}

/// A Subagent that still runs, with a command that it calls.
fn running_subagent(log: &mut Log<'_>, id: &str, description: &str) {
    let mut call = create(
        &format!("{id}-call"),
        json!({
            "type": "tool_call",
            "call_id": format!("{id}-call"),
            "tool_name": "Bash",
            "tool_kind": "command",
            "input": { "command": "cargo test" },
            "title": "cargo test",
            "output": "",
            "status": "in_progress",
        }),
    );
    call["item"]["scope"] = id.into();
    let start = create(
        &format!("{id}-start"),
        json!({
            "type": "subagent_started",
            "subagent_id": id,
            "description": description,
            "harness_ids": [format!("toolu_{id}")],
            "status": "in_progress",
        }),
    );
    log.append([start, call]);
}

fn a_steady(extra: Value) -> FakeSteady {
    let steady = FakeSteady::new();
    steady.upsert_index_record("project", "stead", json!({ "path": CWD, "title": "stead" }));
    put_thread(&steady, extra);
    Log::new(&steady);
    steady.respond_with(|body, _| {
        Some(Outcome::Result(match body {
            RequestBody::ThreadSetDraft { .. } => ResponseBody::ThreadDraftSet,
            RequestBody::BackgroundWorkStop { .. } => ResponseBody::BackgroundWorkStopRequested,
            RequestBody::SubagentStop { .. } => ResponseBody::SubagentStopRequested,
            RequestBody::ThreadStop { .. } => ResponseBody::ThreadStopRequested,
            RequestBody::ThreadInterrupt { .. } => ResponseBody::ThreadInterruptRequested,
            _ => return None,
        }))
    });
    steady
}

/// A Thread with a running command and a Subagent that Claude also lists as Background work,
/// after a finished reply.
fn a_busy_thread() -> FakeSteady {
    let steady = a_steady(json!({
        "background_work": reported(&[
            command("bash_1", "npm run dev"),
            json!({
                "id": "task_1",
                "kind": "subagent",
                "description": "Review the parser",
                "started_at": "2026-12-24T11:59:30.000Z",
            }),
        ]),
    }));
    let mut log = Log::new(&steady);
    log.append([
        started(),
        text("a1", "assistant_message", "Both are running."),
    ]);
    running_subagent(&mut log, "sub1", "Review the parser");
    log.append([completed("done")]);
    steady
}

/// Moves from the composer to the sidebar.
fn focus_sidebar(driver: &mut Driver) {
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    driver.key(control('w'));
    driver.key(KeyCode::Char('w'));
}

/// `prefix g`.
fn open_list(driver: &mut Driver) {
    driver.key(control(' '));
    driver.key(KeyCode::Char('g'));
}

fn wait_for_result(driver: &mut Driver, expected: ResponseBody) {
    driver.wait_for(|event| {
        matches!(event, ClientEvent::Response { outcome: Outcome::Result(body), .. } if *body == expected)
    });
}

fn open(steady: &FakeSteady) -> Driver {
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    driver.tick_at(0);
    driver
}

#[test]
fn an_idle_thread_says_how_much_runs_in_the_sidebar_and_the_status_line() {
    let steady = a_steady(json!({ "background_work": two_running() }));
    let driver = open(&steady);

    assert_shows(&driver, "○ Idle · 2 running");
    assert_shows(&driver, "connected · idle · 2 running");
}

#[test]
fn a_harness_that_does_not_report_background_work_shows_plain_idle() {
    let steady = a_steady(json!({}));
    let driver = open(&steady);

    assert_shows(&driver, "○ Idle · local");
    assert_shows(&driver, "connected · idle ");
    assert_hides(&driver, "running");
}

#[test]
fn the_line_above_the_composer_counts_background_work_and_subagents() {
    let steady = a_busy_thread();
    let mut driver = open(&steady);

    // The Subagent that Claude lists as Background work is counted once.
    assert_shows(&driver, "1 agent, 1 command running");
    assert_app_snapshots!(driver, "running_line");
}

#[test]
fn prefix_g_lists_each_entry_with_its_kind_description_and_running_time() {
    let steady = a_busy_thread();
    let mut driver = open(&steady);

    open_list(&mut driver);

    assert_shows(&driver, "Running work");
    assert_shows(&driver, "› Command   npm run dev");
    assert_shows(&driver, "1m 05s");
    assert_shows(&driver, "  Subagent  Review the parser");
    assert_shows(&driver, "30s");
    assert_app_snapshots!(driver, "list");

    driver.key(KeyCode::Esc);
    assert_hides(&driver, "Running work");
}

#[test]
fn x_stops_the_selected_entry() {
    let steady = a_busy_thread();
    let mut driver = open(&steady);

    open_list(&mut driver);
    assert_shows(&driver, "x stops");
    driver.key(KeyCode::Char('x'));
    wait_for_result(&mut driver, ResponseBody::BackgroundWorkStopRequested);

    let stop = RequestBody::BackgroundWorkStop {
        thread_id: ThreadId::new(THREAD),
        work_id: BackgroundWorkId::new("bash_1"),
    };
    assert!(asked(&steady).contains(&stop), "{:?}", asked(&steady));
    assert_shows(&driver, "Running work");
}

#[test]
fn a_subagent_that_no_background_work_stands_for_is_stopped_as_a_subagent() {
    let steady = a_steady(json!({}));
    let mut log = Log::new(&steady);
    log.append([started()]);
    running_subagent(&mut log, "sub1", "Review the parser");
    let mut driver = open(&steady);

    assert_shows(&driver, "1 agent running");
    open_list(&mut driver);
    driver.key(KeyCode::Char('x'));
    wait_for_result(&mut driver, ResponseBody::SubagentStopRequested);

    let stop = RequestBody::SubagentStop {
        thread_id: ThreadId::new(THREAD),
        subagent_id: SubagentId::new("sub1"),
    };
    assert!(asked(&steady).contains(&stop), "{:?}", asked(&steady));
}

#[test]
fn an_entry_that_the_harness_cannot_stop_offers_no_stop() {
    let steady = a_steady(json!({
        "capabilities": ["interrupt"],
        "background_work": two_running(),
    }));
    let mut driver = open(&steady);

    open_list(&mut driver);

    assert_shows(&driver, "npm run dev");
    assert_hides(&driver, "x stops");
    driver.key(KeyCode::Char('x'));
    assert_shows(&driver, "This can't be stopped by itself");
}

#[test]
fn enter_opens_a_subagents_view_and_a_commands_whole_description() {
    let long =
        "npm run dev -- --port 4173 --host 0.0.0.0 --strict-port --open-the-browser-afterwards";
    let steady = a_steady(json!({ "background_work": reported(&[command("bash_1", long)]) }));
    let mut log = Log::new(&steady);
    log.append([started()]);
    running_subagent(&mut log, "sub1", "Review the parser");
    let mut driver = open(&steady);

    open_list(&mut driver);
    assert_hides(&driver, "afterwards");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "afterwards");

    driver.key(KeyCode::Down);
    driver.key(KeyCode::Enter);
    assert_hides(&driver, "Running work");
    // The Subagent View.
    assert_shows(&driver, "via parent");
    assert_shows(&driver, "cargo test");
}

#[test]
fn a_click_on_the_line_or_on_the_count_opens_the_list() {
    let steady = a_busy_thread();
    let mut driver = open(&steady);

    click_on(&mut driver, "1 agent, 1 command running");
    assert_shows(&driver, "Running work");
    driver.key(KeyCode::Esc);

    click_on(&mut driver, "idle · 2 running");
    assert_shows(&driver, "Running work");
}

#[test]
fn with_subagents_hidden_the_line_is_the_only_place_they_show() {
    let steady = a_steady(json!({ "state": "working" }));
    let mut log = Log::new(&steady);
    log.append([started()]);
    running_subagent(&mut log, "sub1", "Review the parser");
    running_subagent(&mut log, "sub2", "Review the renderer");
    let mut driver = open(&steady);
    assert_shows(&driver, "Review the parser");

    driver.save_config("[conversation]\nsubagents = \"hide\"\n");

    assert_hides(&driver, "Review the parser");
    assert_hides(&driver, "Review the renderer");
    assert_shows(&driver, "2 agents running");

    log.stream(
        &mut driver,
        [
            set_status("sub1-start", "completed"),
            set_status("sub2-start", "completed"),
        ],
    );
    assert_hides(&driver, "agents running");
}

#[test]
fn prefix_g_with_nothing_running_claims_no_more_than_the_harness_says() {
    let steady = a_steady(json!({ "background_work": reported(&[]) }));
    let mut driver = open(&steady);
    open_list(&mut driver);
    assert_hides(&driver, "Running work");
    assert_shows(&driver, "Nothing is running");

    let steady = a_steady(json!({}));
    let mut driver = open(&steady);
    open_list(&mut driver);
    assert_shows(&driver, "No running work is reported");
    assert_hides(&driver, "Nothing is running");
}

/// The request that Stop sends for an idle Thread.
fn stop_all() -> RequestBody {
    RequestBody::ThreadStop {
        thread_id: ThreadId::new(THREAD),
    }
}

#[test]
fn stop_on_an_idle_thread_stops_all_of_its_background_work() {
    let steady = a_steady(json!({ "background_work": two_running() }));
    let mut driver = open(&steady);
    assert_shows(&driver, "C-c stop");

    // `C-c` leaves INSERT, and the next one stops.
    driver.key(control('c'));
    driver.key(control('c'));
    wait_for_result(&mut driver, ResponseBody::ThreadStopRequested);

    assert!(asked(&steady).contains(&stop_all()), "{:?}", asked(&steady));
    assert_shows(&driver, "Stopping the Background work");
    assert_hides(&driver, "again to quit");
}

#[test]
fn work_that_an_interrupted_turn_left_running_shows_and_stops_too() {
    let steady = a_steady(json!({ "state": "interrupted", "background_work": two_running() }));
    let mut driver = open(&steady);

    assert_shows(&driver, "Interrupted · 2 running");
    assert_shows(&driver, "connected · idle · 2 running");

    driver.key(control('c'));
    driver.key(control('c'));
    wait_for_result(&mut driver, ResponseBody::ThreadStopRequested);
    assert!(asked(&steady).contains(&stop_all()), "{:?}", asked(&steady));
}

#[test]
fn stop_clears_what_is_written_before_it_stops_anything() {
    let steady = a_steady(json!({ "background_work": two_running() }));
    let mut driver = open(&steady);
    driver.paste("half a message");

    driver.key(control('c'));
    driver.key(control('c'));

    assert_hides(&driver, "half a message");
    assert!(
        !asked(&steady).contains(&stop_all()),
        "{:?}",
        asked(&steady)
    );
}

#[test]
fn where_stopping_a_turn_also_ends_background_work_the_ui_says_so() {
    let capabilities = ["interrupt", "stop_ends_background_work"];
    let steady = a_steady(json!({ "state": "working", "capabilities": capabilities }));
    let mut log = Log::new(&steady);
    log.append([started()]);
    running_subagent(&mut log, "sub1", "Review the parser");
    let mut driver = open(&steady);

    assert_shows(&driver, "interrupt, ends Background work");
    open_list(&mut driver);
    assert_shows(&driver, "Stopping a Turn also ends its Background work.");
    driver.key(KeyCode::Esc);

    driver.key(control('c'));
    driver.key(control('c'));
    assert_shows(&driver, "its Background work ends with it");
}

/// A Turn that the Harness started for this cause, after the reply to a message.
fn turn_with_cause(cause: Value) -> FakeSteady {
    let steady = a_steady(json!({ "background_work": reported(&[]) }));
    let mut log = Log::new(&steady);
    log.append([
        read(user("u1", "Run the tests in the background")),
        started(),
        text("a1", "assistant_message", "They are running."),
        completed("done1"),
        create(
            "started2",
            json!({ "type": "turn_started", "cause": cause }),
        ),
        text("a2", "assistant_message", "All of them pass."),
        completed("done2"),
    ]);
    steady
}

#[test]
fn a_turn_that_background_work_started_says_so_where_the_message_would_be() {
    let cause = json!({
        "type": "background_work",
        "finished": [command("bash_1", "npm test")],
    });
    let steady = turn_with_cause(cause);
    let mut driver = open(&steady);

    assert_shows(&driver, "Background command finished: npm test");
    assert_app_snapshots!(driver, "turn_cause");
    let screen = driver.screen();
    let line = screen.find("Background command finished").unwrap();
    assert!(screen.find("They are running.").unwrap() < line, "{screen}");
    assert!(line < screen.find("All of them pass.").unwrap(), "{screen}");
}

#[test]
fn other_causes_of_a_turn_have_their_own_lines() {
    let two = json!({
        "type": "background_work",
        "finished": [
            command("bash_1", "npm test"),
            { "id": "task_1", "kind": "subagent", "description": "Review the parser" },
        ],
    });
    for (cause, line) in [
        (two, "Background work finished: npm test, Review the parser"),
        (
            json!({ "type": "background_work", "finished": [] }),
            "Background work reported",
        ),
        (
            json!({ "type": "harness" }),
            "The Harness started this Turn",
        ),
    ] {
        let steady = turn_with_cause(cause);
        let driver = open(&steady);
        assert_shows(&driver, line);
    }
}

/// A message from Stead for these reasons, which starts a Turn.
fn stead_message(reasons: &[&str], text: &str) -> Value {
    let reasons: Vec<_> = reasons.iter().map(|it| json!({ "type": it })).collect();
    read(create(
        "stead1",
        json!({
            "type": "user_message",
            "text": text,
            "attachments": [],
            "sender": { "type": "stead", "reasons": reasons },
        }),
    ))
}

const CONTINUE: &str = "[Stead] This is an automatic message, not from the user.\n\n\
                        Steady restarted. Continue where you left off.";

#[test]
fn a_message_from_stead_is_one_row_with_its_reason_that_opens_to_its_text() {
    let steady = a_steady(json!({}));
    let mut log = Log::new(&steady);
    log.append([stead_message(&["interrupted_turn"], CONTINUE), started()]);
    let mut driver = open(&steady);

    assert_shows(&driver, "Stead · Continued after a restart");
    assert_hides(&driver, "not from the user");

    click_on(&mut driver, "Stead · Continued after a restart");
    assert_shows(
        &driver,
        "[Stead] This is an automatic message, not from the user.",
    );
    assert_shows(&driver, "Steady restarted. Continue where you left off.");
    assert_app_snapshots!(driver, "stead_message_open");

    click_on(&mut driver, "Stead · Continued after a restart");
    assert_hides(&driver, "not from the user");
}

#[test]
fn each_reason_of_a_message_from_stead_is_named_once() {
    let reasons = [
        "lost_background_work",
        "lost_background_work",
        "delegated_tasks",
    ];
    let steady = a_steady(json!({}));
    let mut log = Log::new(&steady);
    log.append([stead_message(&reasons, CONTINUE), started()]);
    let driver = open(&steady);

    assert_shows(&driver, "Stead · Background work was lost, Delegated tasks");

    let steady = a_steady(json!({}));
    let mut log = Log::new(&steady);
    log.append([stead_message(&["usage_limit_reset"], CONTINUE), started()]);
    let driver = open(&steady);
    assert_shows(&driver, "Stead · Continued after the usage limit reset");
}

/// Refuses, as Steady does, what would stop the Background work and says nothing of it, and
/// accepts the rest.
fn refuse_unless_told(steady: &FakeSteady) {
    let harnesses: Vec<HarnessInfo> = vec![harness("claude"), harness("codex")];
    steady.respond_with(move |body, _| {
        let refused = || {
            let work: Vec<BackgroundWork> = serde_json::from_value(json!([
                command("bash_1", "npm run dev"),
                { "id": "mon_1", "kind": "monitor", "description": "watch the logs" },
            ]))
            .unwrap();
            Outcome::Error(RequestError::background_work_running(
                "the Thread's Background work would stop",
                work,
            ))
        };
        Some(match body {
            RequestBody::HarnessList => Outcome::Result(ResponseBody::HarnessList {
                harnesses: harnesses.clone(),
            }),
            RequestBody::ThreadSetDraft { .. } => Outcome::Result(ResponseBody::ThreadDraftSet),
            RequestBody::ThreadFreshSession {
                on_background_work: None,
                ..
            }
            | RequestBody::ThreadSetOptions {
                on_background_work: None,
                ..
            } => refused(),
            RequestBody::ThreadFreshSession { .. } => {
                Outcome::Result(ResponseBody::ThreadFreshSessionStarted)
            }
            RequestBody::ThreadSetOptions {
                options,
                on_background_work,
                ..
            } => {
                let mut thread = a_thread(THREAD, CWD, Some("Fix the build"));
                let waits = *on_background_work == Some(ProfileSwitchTiming::WhenFinished);
                thread.profile = match &options.profile {
                    Some(profile) if !waits => profile.clone(),
                    _ => "claude".to_owned(),
                };
                Outcome::Result(ResponseBody::ThreadOptionsSet {
                    thread: Box::new(thread),
                })
            }
            _ => return None,
        })
    });
}

fn harness(slug: &str) -> HarnessInfo {
    let found = HarnessBinary::Found {
        path: format!("/usr/local/bin/{slug}"),
        version: None,
        tested: true,
    };
    HarnessInfo {
        id: slug.to_owned(),
        name: slug.to_owned(),
        binary: found.clone(),
        tested_versions: None,
        signs_in: true,
        profiles: vec![HarnessProfileInfo {
            slug: slug.to_owned(),
            name: None,
            configured: true,
            enabled: true,
            binary: found,
            instructions: None,
            continuation_key: None,
            billing_account: None,
        }],
    }
}

fn run_command(driver: &mut Driver, command: &str) {
    type_text(driver, command);
    // It closes the popover that offers the command, so that `Enter` sends it.
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Enter);
}

fn wait_for_refusal(driver: &mut Driver) {
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response { outcome: Outcome::Error(error), .. }
                if error.code == ErrorCode::BackgroundWorkRunning
        )
    });
}

fn fresh_session(on_background_work: Option<FreshSessionBackgroundWork>) -> RequestBody {
    RequestBody::ThreadFreshSession {
        thread_id: ThreadId::new(THREAD),
        on_background_work,
    }
}

fn switch_to_codex(on_background_work: Option<ProfileSwitchTiming>) -> RequestBody {
    RequestBody::ThreadSetOptions {
        thread_id: ThreadId::new(THREAD),
        options: ThreadOptions {
            profile: Some("codex".to_owned()),
            ..ThreadOptions::default()
        },
        on_background_work,
    }
}

#[test]
fn clear_asks_whether_to_stop_the_work_and_stops_it_by_default() {
    let steady = a_steady(json!({ "background_work": two_running() }));
    refuse_unless_told(&steady);
    let mut driver = open(&steady);

    run_command(&mut driver, "/clear");
    wait_for_refusal(&mut driver);

    assert_shows(&driver, "Start a Fresh session?");
    assert_shows(&driver, "Command   npm run dev");
    assert_shows(&driver, "Monitor   watch the logs");
    assert_shows(&driver, "› Stop the work");
    assert_shows(&driver, "  Keep it running");
    assert_app_snapshots!(driver, "clear_question");
    driver.key(KeyCode::Enter);
    wait_for_result(&mut driver, ResponseBody::ThreadFreshSessionStarted);
    let sent = fresh_session(Some(FreshSessionBackgroundWork::Stop));
    assert!(asked(&steady).contains(&sent), "{:?}", asked(&steady));
    assert_hides(&driver, "Start a Fresh session?");
}

#[test]
fn clear_can_keep_the_work_running_where_the_harness_can() {
    let steady = a_steady(json!({ "background_work": two_running() }));
    refuse_unless_told(&steady);
    let mut driver = open(&steady);

    run_command(&mut driver, "/clear");
    wait_for_refusal(&mut driver);
    driver.key(KeyCode::Down);
    driver.key(KeyCode::Enter);
    wait_for_result(&mut driver, ResponseBody::ThreadFreshSessionStarted);

    let sent = fresh_session(Some(FreshSessionBackgroundWork::Keep));
    assert!(asked(&steady).contains(&sent), "{:?}", asked(&steady));

    // Without a Fresh session command of its own, the Harness can't keep it.
    let steady = a_steady(json!({
        "background_work": two_running(),
        "capabilities": ["interrupt"],
    }));
    refuse_unless_told(&steady);
    let mut driver = open(&steady);
    run_command(&mut driver, "/clear");
    wait_for_refusal(&mut driver);
    assert_shows(&driver, "› Stop the work");
    assert_hides(&driver, "Keep it running");
    driver.key(KeyCode::Esc);
    assert_hides(&driver, "Start a Fresh session?");
    assert!(!asked(&steady).contains(&fresh_session(Some(FreshSessionBackgroundWork::Stop))));
}

#[test]
fn a_profile_switch_asks_whether_to_switch_now_or_when_the_work_finishes() {
    for (keys, timing, told) in [
        (0, ProfileSwitchTiming::Now, "Switched profile to codex"),
        (
            1,
            ProfileSwitchTiming::WhenFinished,
            "Switching to codex once the Background work finishes",
        ),
    ] {
        let steady = a_steady(json!({ "background_work": two_running() }));
        refuse_unless_told(&steady);
        let mut driver = open(&steady);

        // From the Thread options.
        driver.key(control('o'));
        steady.wait_for_request(|body| matches!(body, RequestBody::HarnessList));
        driver.wait_for(|event| {
            matches!(
                event,
                ClientEvent::Response {
                    outcome: Outcome::Result(ResponseBody::HarnessList { .. }),
                    ..
                }
            )
        });
        driver.key(KeyCode::Enter);
        driver.paste("codex");
        driver.key(KeyCode::Enter);
        wait_for_refusal(&mut driver);

        assert_shows(&driver, "Switch the Harness profile?");
        assert_shows(&driver, "Command   npm run dev");
        assert_shows(&driver, "Monitor   watch the logs");
        assert_shows(&driver, "› Switch now");
        assert_shows(&driver, "  Switch when it finishes");
        if keys == 0 {
            assert_app_snapshots!(driver, "switch_question");
        }
        for _ in 0..keys {
            driver.key(KeyCode::Down);
        }
        driver.key(KeyCode::Enter);
        driver.wait_for(|event| {
            matches!(
                event,
                ClientEvent::Response {
                    outcome: Outcome::Result(ResponseBody::ThreadOptionsSet { .. }),
                    ..
                }
            )
        });

        let sent = switch_to_codex(Some(timing));
        assert!(asked(&steady).contains(&sent), "{:?}", asked(&steady));
        assert_shows(&driver, told);
    }
}

#[test]
fn changed_profile_settings_show_on_the_thread_with_apply_now() {
    let steady = a_steady(json!({
        "background_work": two_running(),
        "pending_profile_settings": true,
    }));
    steady.respond_with(|body, _| {
        let RequestBody::ThreadApplyProfileSettings { .. } = body else {
            return None;
        };
        Some(Outcome::Result(ResponseBody::ThreadProfileSettingsApplied))
    });
    let mut driver = open(&steady);

    assert_shows(&driver, "Profile settings pending");
    assert_shows(&driver, "[1] Apply now");
    assert_app_snapshots!(driver, "pending_settings");
    click_on(&mut driver, "Apply now");
    wait_for_result(&mut driver, ResponseBody::ThreadProfileSettingsApplied);

    let sent = RequestBody::ThreadApplyProfileSettings {
        thread_id: ThreadId::new(THREAD),
    };
    assert!(asked(&steady).contains(&sent), "{:?}", asked(&steady));
}

#[test]
fn a_profile_switch_that_waits_can_be_cancelled() {
    let steady = a_steady(json!({
        "background_work": two_running(),
        "pending_profile_switch": "codex",
    }));
    steady.respond_with(|body, _| {
        let RequestBody::ThreadCancelProfileSwitch { .. } = body else {
            return None;
        };
        Some(Outcome::Result(ResponseBody::ThreadProfileSwitchCancelled))
    });
    let mut driver = open(&steady);

    assert_shows(
        &driver,
        "Switches to codex once the Background work finishes.",
    );
    click_on(&mut driver, "Cancel switch");
    wait_for_result(&mut driver, ResponseBody::ThreadProfileSwitchCancelled);
}

#[test]
fn archiving_by_hand_lists_the_work_that_will_stop_with_the_terminal_warning() {
    let steady = a_steady(json!({ "background_work": two_running() }));
    steady.upsert_index_record(
        "terminal",
        "trm_1",
        json!({
            "kind": "shell",
            "state": { "type": "running" },
            "cwd": CWD,
            "foreground_program": { "name": "vim", "is_shell": false },
            "attachable": true,
        }),
    );
    steady.upsert_index_record(
        "open_items",
        "stead",
        json!({
            "layouts": {
                THREAD: {
                    "version": 1,
                    "revision": 1,
                    "conversation_pane": { "terminal": "trm_1", "visible": false },
                    "tabs": [],
                }
            }
        }),
    );
    let mut driver = open(&steady);

    // `a` on the Thread's row of the sidebar archives it.
    focus_sidebar(&mut driver);
    driver.key(KeyCode::Char('a'));

    assert_shows(&driver, "Archive the Thread?");
    assert_shows(&driver, "Background work that will stop:");
    assert_shows(&driver, "Command   npm run dev");
    assert_shows(&driver, "Monitor   watch the logs");
    assert_shows(&driver, "1 Terminal program is running.");
    assert_shows(&driver, "Archiving stops its Terminals and running work.");
    assert_app_snapshots!(driver, "archive_warning");
}

#[test]
fn x_never_stops_another_entry_than_the_one_that_was_selected() {
    let steady = a_steady(json!({ "background_work": two_running() }));
    let mut driver = open(&steady);
    open_list(&mut driver);
    driver.key(KeyCode::Down);

    // The selected monitor ends before `x` reaches it.
    put_thread(
        &steady,
        json!({ "background_work": reported(&[command("bash_1", "npm run dev")]) }),
    );
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexChange { .. }));
    assert_hides(&driver, "x stops");
    driver.key(KeyCode::Char('x'));

    assert_shows(&driver, "That one is no longer running");
    assert_eq!(
        asked(&steady)
            .iter()
            .filter(|body| matches!(body, RequestBody::BackgroundWorkStop { .. }))
            .count(),
        0
    );
}

#[test]
fn apply_now_shows_beside_continue_after_an_interrupted_turn() {
    let steady = a_steady(json!({
        "state": "interrupted",
        "background_work": two_running(),
        "pending_profile_settings": true,
    }));
    let driver = open(&steady);

    assert_shows(&driver, "Turn interrupted");
    assert_shows(&driver, "Changed profile settings are waiting.");
    assert_shows(&driver, "[1] Continue");
    assert_shows(&driver, "[2] Apply now");
}

#[test]
fn stop_works_wherever_the_status_line_counts_what_runs() {
    let steady = a_steady(json!({
        "state": "waiting_for_reset",
        "background_work": two_running(),
    }));
    let mut driver = open(&steady);
    assert_shows(&driver, "connected · idle · 2 running");

    driver.key(control('c'));
    driver.key(control('c'));
    wait_for_result(&mut driver, ResponseBody::ThreadStopRequested);

    assert!(asked(&steady).contains(&stop_all()), "{:?}", asked(&steady));
    assert_shows(
        &driver,
        "Stopping the Background work and the scheduled resume",
    );
}

#[test]
fn a_subagent_that_the_harness_gives_no_start_for_runs_from_its_item() {
    // Started five seconds before the test's now.
    let id = "01MAKYR3KR0000000000000000";
    let steady = a_steady(json!({
        "background_work": reported(&[
            json!({ "id": "task_1", "kind": "subagent", "description": "Review the parser" }),
        ]),
    }));
    let mut log = Log::new(&steady);
    log.append([create(
        id,
        json!({
            "type": "subagent_started",
            "subagent_id": "sub1",
            "description": "Review the parser",
            "harness_ids": [],
            "status": "in_progress",
        }),
    )]);
    let mut driver = open(&steady);

    open_list(&mut driver);

    assert_shows(&driver, "Review the parser");
    assert_shows(&driver, " 5s ");
}

#[test]
fn interrupting_for_a_message_also_says_what_ends_with_the_turn() {
    let capabilities = ["interrupt", "stop_ends_background_work"];
    let steady = a_steady(json!({ "state": "working", "capabilities": capabilities }));
    let mut log = Log::new(&steady);
    log.append([started()]);
    let mut driver = open(&steady);

    // `A-Enter` sends the other way, which interrupts where the Harness can't steer.
    driver.paste("stop that");
    driver.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));

    assert_shows(&driver, "its Background work ends with it");
}
