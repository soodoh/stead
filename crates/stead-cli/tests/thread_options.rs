//! Integration tests and snapshots for the Thread options popup, `/model`, clicking a statusline
//! chip, `Shift-Tab` mode cycling, `model_list` model/effort choices, model options, profile switch
//! warnings, and `implement_plan` turning off plan mode.

mod common;

use std::collections::BTreeMap;

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::FakeSteady;
use common::open_thread::*;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Size;
use serde_json::json;
use stead_client::ClientEvent;
use stead_protocol::harness::{HarnessBinary, HarnessInfo, HarnessProfileInfo, ModelInfo};
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::thread::{AccessLevel, ModelOptionValue, ThreadOptions};
use stead_protocol::thread_log::ThreadId;

fn is_index_change(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::EnvironmentIndexChange { .. })
}

fn found_binary(path: &str) -> HarnessBinary {
    HarnessBinary::Found {
        path: path.to_owned(),
        version: Some("1.0.0".to_owned()),
        tested: true,
    }
}

fn harness_fixture() -> Vec<HarnessInfo> {
    vec![
        HarnessInfo {
            id: "claude".to_owned(),
            name: "Claude Code".to_owned(),
            binary: found_binary("/usr/bin/claude"),
            tested_versions: None,
            signs_in: true,
            profiles: vec![
                HarnessProfileInfo {
                    slug: "claude".to_owned(),
                    name: Some("Personal".to_owned()),
                    configured: true,
                    enabled: true,
                    binary: found_binary("/usr/bin/claude"),
                    instructions: None,
                    continuation_key: Some("claude:/home/me/.claude".to_owned()),
                    billing_account: Some("acct-personal".to_owned()),
                },
                HarnessProfileInfo {
                    slug: "claude-work".to_owned(),
                    name: Some("Work".to_owned()),
                    configured: true,
                    enabled: true,
                    binary: found_binary("/usr/bin/claude"),
                    instructions: None,
                    continuation_key: Some("claude:/work/.claude".to_owned()),
                    billing_account: Some("acct-work".to_owned()),
                },
                HarnessProfileInfo {
                    slug: "claude-same-key".to_owned(),
                    name: Some("Alt Billing".to_owned()),
                    configured: true,
                    enabled: true,
                    binary: found_binary("/usr/bin/claude"),
                    instructions: None,
                    continuation_key: Some("claude:/home/me/.claude".to_owned()),
                    billing_account: Some("acct-other".to_owned()),
                },
            ],
        },
        HarnessInfo {
            id: "codex".to_owned(),
            name: "Codex".to_owned(),
            binary: found_binary("/usr/bin/codex"),
            tested_versions: None,
            signs_in: true,
            profiles: vec![HarnessProfileInfo {
                slug: "codex".to_owned(),
                name: Some("Codex Team".to_owned()),
                configured: true,
                enabled: true,
                binary: found_binary("/usr/bin/codex"),
                instructions: None,
                continuation_key: Some("codex:/home/me/.codex".to_owned()),
                billing_account: Some("acct-codex".to_owned()),
            }],
        },
    ]
}

fn model_fixture() -> Vec<ModelInfo> {
    vec![
        ModelInfo {
            id: "model-known".to_owned(),
            name: "Known Model".to_owned(),
            description: Some("Has explicit effort levels.".to_owned()),
            effort_levels: Some(vec![
                "low".to_owned(),
                "medium".to_owned(),
                "high".to_owned(),
            ]),
            default_effort: Some("medium".to_owned()),
            hidden: false,
            favorite: true,
            custom: false,
        },
        ModelInfo {
            id: "model-unknown-effort".to_owned(),
            name: "Mystery Model".to_owned(),
            description: None,
            effort_levels: None,
            default_effort: None,
            hidden: false,
            favorite: false,
            custom: true,
        },
        ModelInfo {
            id: "model-secret".to_owned(),
            name: "Hidden Model".to_owned(),
            description: None,
            effort_levels: None,
            default_effort: None,
            hidden: true,
            favorite: false,
            custom: false,
        },
    ]
}

fn respond_options(steady: &FakeSteady) {
    let harnesses = harness_fixture();
    let models = model_fixture();
    steady.respond_with(move |body, _| match body {
        RequestBody::ViewActivity { .. } => Some(Outcome::Result(ResponseBody::ViewActivityNoted)),
        RequestBody::ViewClose { .. } => Some(Outcome::Result(ResponseBody::ViewClosed)),
        RequestBody::HarnessList => Some(Outcome::Result(ResponseBody::HarnessList {
            harnesses: harnesses.clone(),
        })),
        RequestBody::ModelList { profile, .. } => Some(Outcome::Result(ResponseBody::ModelList {
            profile: profile.clone(),
            models: models.clone(),
            default_model: Some("model-known".to_owned()),
            read_at: None,
            error: None,
        })),
        RequestBody::ThreadSetOptions {
            thread_id, options, ..
        } => {
            let mut thread = a_thread(thread_id.as_str(), CWD, Some("Fix the build"));
            thread.profile = options
                .profile
                .clone()
                .unwrap_or_else(|| "claude".to_owned());
            thread.model = options.model.clone().filter(|m| !m.is_empty());
            thread.effort = options.effort.clone().filter(|e| !e.is_empty());
            thread.access_level = options.access_level.unwrap_or(AccessLevel::Supervised);
            thread.plan_mode = options.plan_mode.unwrap_or(false);
            for (k, v) in &options.model_options {
                if let Some(val) = v {
                    thread.model_options.insert(k.clone(), val.clone());
                }
            }
            Some(Outcome::Result(ResponseBody::ThreadOptionsSet {
                thread: Box::new(thread),
            }))
        }
        RequestBody::ThreadSend { .. } => Some(Outcome::Result(ResponseBody::ThreadSent {
            item_id: stead_protocol::thread_log::ItemId::new("sent-1"),
            queued: false,
        })),
        _ => None,
    });
}

fn open_with_record(steady: &FakeSteady, record: serde_json::Value) -> AppDriver<SteadTui> {
    respond_options(steady);
    let mut log = Log::new(steady);
    log.append([
        user("m1", "Hello"),
        started(),
        set_turn("m1"),
        completed("f1"),
    ]);
    steady.upsert_index_record("project", "stead", json!({ "path": CWD, "title": "stead" }));
    steady.upsert_index_record("thread", THREAD, record);
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    driver
}

fn wait_for_metadata(driver: &mut AppDriver<SteadTui>, steady: &FakeSteady) {
    steady.wait_for_request(|body| matches!(body, RequestBody::HarnessList));
    steady.wait_for_request(|body| matches!(body, RequestBody::ModelList { .. }));
    driver.wait_for(is_response);
    driver.wait_for(is_response);
}

#[test]
fn popup_with_no_model_options_and_capability_filtering() {
    let steady = FakeSteady::new();
    let mut driver = open_with_record(
        &steady,
        json!({
            "cwd": CWD,
            "title": "Fix the build",
            "profile": "claude",
            "harness": "claude",
            "model": "model-known",
            "effort": "medium",
            "access_level": "supervised",
            "plan_mode": false,
            "capabilities": ["set_model", "set_effort", "supervised_access", "auto_accept_edits_access"],
            "offered_model_options": [],
            "state": "idle",
            "project_id": "stead",
            "empty": false,
            "updated_at": "2026-12-24T12:00:00.000Z"
        }),
    );

    // Open with C-o.
    driver.key(control('o'));
    wait_for_metadata(&mut driver, &steady);
    assert_shows(&driver, "Thread options");
    assert_shows(&driver, "Profile");
    assert_shows(&driver, "Model");
    assert_shows(&driver, "Effort");
    assert_shows(&driver, "Access level");
    // Unsupported capability (`plan_mode`) is hidden.
    assert_hides(&driver, "Plan mode");
    assert_app_snapshots!(driver, "no_model_options");

    // Access level picker offers only supported levels.
    driver.key(KeyCode::Down); // Model
    driver.key(KeyCode::Down); // Effort
    driver.key(KeyCode::Down); // Access level
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "supervised");
    assert_shows(&driver, "accept edits");
    assert_hides(&driver, "full access");
    assert_hides(&driver, "auto");
    driver.key(KeyCode::Esc); // back to overview
    driver.key(KeyCode::Esc); // close popup
    assert_hides(&driver, "Thread options");

    // Open with `prefix o` (C-Space o).
    driver.key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
    driver.key(KeyCode::Char('o'));
    assert_shows(&driver, "Thread options");
    driver.key(KeyCode::Esc);

    // Clicking a statusline chip opens the popup focused on that field.
    click_on(&mut driver, "model-known");
    assert_shows(&driver, "Thread options");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Thread options · Model");
}

#[test]
fn popup_model_options_ordering_states_and_toggling() {
    let steady = FakeSteady::new();
    let mut driver = open_with_record(
        &steady,
        json!({
            "cwd": CWD,
            "title": "Fix the build",
            "profile": "claude",
            "harness": "claude",
            "model": "model-known",
            "effort": "high",
            "model_options": {
                "turbo-q": true,
                "style-k": "terse",
                "paused-opt": true
            },
            "offered_model_options": [
                {
                    "id": "style-k",
                    "name": "Style",
                    "description": "Controls response verbosity.",
                    "choices": [
                        { "value": "normal", "name": "Normal" },
                        { "value": "terse", "name": "Terse" }
                    ],
                    "value": "normal"
                },
                {
                    "id": "turbo-q",
                    "name": "Turbo",
                    "description": "Speeds up replies; may cost more.",
                    "category": "speed",
                    "value": null
                },
                {
                    "id": "paused-opt",
                    "name": "Burst",
                    "description": "Runs larger workflows.",
                    "value": false,
                    "held_back": "in cooldown for 5m"
                }
            ],
            "access_level": "supervised",
            "plan_mode": false,
            "capabilities": [
                "set_model",
                "set_effort",
                "set_model_option",
                "supervised_access",
                "auto_accept_edits_access",
                "plan_mode"
            ],
            "state": "idle",
            "project_id": "stead",
            "empty": false,
            "updated_at": "2026-12-24T12:00:00.000Z"
        }),
    );

    driver.key(control('o'));
    wait_for_metadata(&mut driver, &steady);
    let screen = driver.screen();
    // Speed option comes right after Model and before Effort.
    let model_pos = screen.find("Model").expect("Model row");
    let turbo_pos = screen.find("Turbo").expect("Turbo row");
    let effort_pos = screen.find("Effort").expect("Effort row");
    let style_pos = screen.find("Style").expect("Style row");
    assert!(model_pos < turbo_pos && turbo_pos < effort_pos && effort_pos < style_pos);
    // Required status annotations and descriptions.
    assert_shows(&driver, "not checked for this model");
    assert_shows(&driver, "from the next message");
    assert_shows(&driver, "held back: in cooldown for 5m");
    assert_shows(&driver, "Speeds up replies; may cost more.");
    assert_shows(&driver, "Controls response verbosity.");
    assert_shows(&driver, "Runs larger workflows.");
    assert_app_snapshots!(driver, "model_options");

    // Toggle the switch option (`turbo-q`, currently true -> sends false).
    driver.key(KeyCode::Down); // Model
    driver.key(KeyCode::Down); // Turbo (speed)
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| matches!(body, RequestBody::ThreadSetOptions { .. }));
    assert!(asked(&steady).contains(&RequestBody::ThreadSetOptions {
        thread_id: ThreadId::new(THREAD),
        options: ThreadOptions {
            model_options: BTreeMap::from([(
                "turbo-q".to_owned(),
                Some(ModelOptionValue::Switch(false)),
            )]),
            ..ThreadOptions::default()
        },
        on_background_work: None,
    }));

    // Choose a choice-type option (`style-k`).
    driver.key(KeyCode::Down); // Effort
    driver.key(KeyCode::Down); // Style
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Thread options · Style");
    driver.key(KeyCode::Up); // Normal (first)
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadSetOptions { options, .. }
                if options.model_options.contains_key("style-k")
        )
    });
    assert!(asked(&steady).contains(&RequestBody::ThreadSetOptions {
        thread_id: ThreadId::new(THREAD),
        options: ThreadOptions {
            model_options: BTreeMap::from([(
                "style-k".to_owned(),
                Some(ModelOptionValue::Choice("normal".to_owned())),
            )]),
            ..ThreadOptions::default()
        },
        on_background_work: None,
    }));
}

#[test]
fn profile_switch_warns_for_continuation_key_harness_and_billing_account() {
    let steady = FakeSteady::new();
    let mut driver = open_with_record(
        &steady,
        json!({
            "cwd": CWD,
            "title": "Fix the build",
            "profile": "claude",
            "harness": "claude",
            "access_level": "supervised",
            "plan_mode": false,
            "state": "idle",
            "project_id": "stead",
            "empty": false,
            "updated_at": "2026-12-24T12:00:00.000Z"
        }),
    );

    driver.key(control('o'));
    wait_for_metadata(&mut driver, &steady);
    driver.key(KeyCode::Enter); // open Profile editor
    assert_shows(&driver, "Thread options · Profile");

    // Different Continuation key + billing account, same Harness (`claude-work`).
    driver.key(KeyCode::Down);
    assert_shows(&driver, "Continues by Handoff");
    assert_hides(&driver, "Drops model, effort and model options");
    assert_shows(&driver, "Drops speed");

    // Same Continuation key, different billing account (`claude-same-key`).
    driver.key(KeyCode::Down);
    assert_hides(&driver, "Continues by Handoff");
    assert_hides(&driver, "Drops model, effort and model options");
    assert_shows(&driver, "Drops speed");

    // Different Harness (`codex`): warns on all three.
    driver.key(KeyCode::Down);
    assert_shows(&driver, "Continues by Handoff");
    assert_shows(&driver, "Drops model, effort and model options");
    assert_shows(&driver, "Drops speed");
    assert_app_snapshots!(driver, "profile_warnings");
}

#[test]
fn slash_model_opens_on_model_without_hidden_models_and_allows_unlisted_model_and_unknown_effort() {
    let steady = FakeSteady::new();
    let mut driver = open_with_record(
        &steady,
        json!({
            "cwd": CWD,
            "title": "Fix the build",
            "profile": "claude",
            "harness": "claude",
            "model": "model-unknown-effort",
            "access_level": "supervised",
            "plan_mode": false,
            "state": "idle",
            "project_id": "stead",
            "empty": false,
            "updated_at": "2026-12-24T12:00:00.000Z"
        }),
    );

    // Send exact `/model`: opens Thread options focused on Model.
    type_text(&mut driver, "/model");
    driver.key(KeyCode::Esc); // close popover
    driver.key(KeyCode::Enter);
    wait_for_metadata(&mut driver, &steady);
    assert_shows(&driver, "Thread options");
    driver.key(KeyCode::Enter); // activates focused Model row
    assert_shows(&driver, "Thread options · Model");
    assert_shows(&driver, "Known Model");
    assert_shows(&driver, "Mystery Model");
    assert_hides(&driver, "Hidden Model");

    // Type an unlisted model id and select it.
    type_text(&mut driver, "custom-model-9");
    assert_shows(&driver, "Use \"custom-model-9\"");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| matches!(body, RequestBody::ThreadSetOptions { .. }));
    assert!(asked(&steady).contains(&RequestBody::ThreadSetOptions {
        thread_id: ThreadId::new(THREAD),
        options: ThreadOptions {
            model: Some("custom-model-9".to_owned()),
            ..ThreadOptions::default()
        },
        on_background_work: None,
    }));

    // Effort levels are unknown for `custom-model-9`, so typing any effort works.
    driver.key(KeyCode::Down); // Effort
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Thread options · Effort");
    assert_shows(&driver, "Effort levels unknown");
    type_text(&mut driver, "ultra");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadSetOptions { options, .. } if options.effort.as_deref() == Some("ultra")
        )
    });
}

#[test]
fn shift_tab_cycles_modes_skipping_unsupported_and_implement_plan_exits_plan_mode() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    log.append([
        user("m1", "Plan it"),
        started(),
        set_turn("m1"),
        create(
            "plan1",
            json!({ "type": "plan", "text": "Step 1: ship it." }),
        ),
        completed("f1"),
    ]);
    respond_options(&steady);
    steady.upsert_index_record("project", "stead", json!({ "path": CWD, "title": "stead" }));
    steady.upsert_index_record(
        "thread",
        THREAD,
        json!({
            "cwd": CWD,
            "title": "Fix the build",
            "profile": "claude",
            "harness": "claude",
            "access_level": "supervised",
            "plan_mode": false,
            "capabilities": ["supervised_access", "plan_mode"],
            "state": "idle",
            "project_id": "stead",
            "empty": false,
            "updated_at": "2026-12-24T12:00:00.000Z"
        }),
    );
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);

    // Shift-Tab skips unsupported `auto_accept_edits_access` and goes straight to plan mode.
    driver.key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    steady.wait_for_request(|body| matches!(body, RequestBody::ThreadSetOptions { .. }));
    driver.wait_for(is_response);
    assert!(asked(&steady).contains(&RequestBody::ThreadSetOptions {
        thread_id: ThreadId::new(THREAD),
        options: ThreadOptions {
            plan_mode: Some(true),
            ..ThreadOptions::default()
        },
        on_background_work: None,
    }));

    // Update the index record as Steady would (plan_mode = true).
    steady.upsert_index_record(
        "thread",
        THREAD,
        json!({
            "cwd": CWD,
            "title": "Fix the build",
            "profile": "claude",
            "harness": "claude",
            "access_level": "supervised",
            "plan_mode": true,
            "capabilities": ["supervised_access", "plan_mode"],
            "state": "idle",
            "project_id": "stead",
            "empty": false,
            "updated_at": "2026-12-24T12:00:00.000Z"
        }),
    );
    driver.wait_for(is_index_change);

    // Implementing the proposed plan turns plan mode off BEFORE sending "Implement the plan.".
    click_on(&mut driver, "Implement");
    steady.wait_for_request(|body| matches!(body, RequestBody::ThreadSend { .. }));
    let reqs = asked(&steady);
    let off_idx = reqs
        .iter()
        .position(|body| {
            matches!(
                body,
                RequestBody::ThreadSetOptions { options, .. } if options.plan_mode == Some(false)
            )
        })
        .expect("plan mode turned off");
    let send_idx = reqs
        .iter()
        .position(|body| {
            matches!(body, RequestBody::ThreadSend { text, .. } if text == "Implement the plan.")
        })
        .expect("implement message sent");
    assert!(off_idx < send_idx);
}

#[test]
fn pi_running_thread_keeps_model_and_effort_and_slash_model_focuses_model() {
    let steady = FakeSteady::new();
    let mut driver = open_with_record(
        &steady,
        json!({
            "cwd": CWD,
            "title": "Pi thread",
            "profile": "pi",
            "harness": "pi",
            "capabilities": ["streaming", "interrupt", "full_access"],
            "model_at_launch": true,
            "effort_at_launch": true,
            "access_level": "full_access",
            "plan_mode": false,
            "state": "idle",
            "project_id": "stead",
            "empty": false,
            "updated_at": "2026-12-24T12:00:00.000Z"
        }),
    );

    // `/model` focuses `Model` immediately before `HarnessList` returns.
    type_text(&mut driver, "/model");
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Thread options");
    assert_shows(&driver, "Profile");
    assert_shows(&driver, "Model");
    assert_shows(&driver, "Effort");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Thread options · Model");
    wait_for_metadata(&mut driver, &steady);
    assert_shows(&driver, "Known Model");
}

#[test]
fn edit_view_pins_query_and_warnings_when_scrolling_at_60x20() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    log.append([user("m1", "Hello"), started(), completed("f1")]);
    let mut claude_profiles = vec![HarnessProfileInfo {
        slug: "claude".to_owned(),
        name: Some("Personal".to_owned()),
        configured: true,
        enabled: true,
        binary: found_binary("/usr/bin/claude"),
        instructions: None,
        continuation_key: Some("claude:/home/me/.claude".to_owned()),
        billing_account: Some("acct-personal".to_owned()),
    }];
    for idx in 1..=13 {
        claude_profiles.push(HarnessProfileInfo {
            slug: format!("claude-{idx:02}"),
            name: Some(format!("Profile {idx:02}")),
            configured: true,
            enabled: true,
            binary: found_binary("/usr/bin/claude"),
            instructions: None,
            continuation_key: Some("claude:/home/me/.claude".to_owned()),
            billing_account: Some("acct-personal".to_owned()),
        });
    }
    let harnesses = vec![
        HarnessInfo {
            id: "claude".to_owned(),
            name: "Claude Code".to_owned(),
            binary: found_binary("/usr/bin/claude"),
            tested_versions: None,
            signs_in: true,
            profiles: claude_profiles,
        },
        HarnessInfo {
            id: "codex".to_owned(),
            name: "Codex".to_owned(),
            binary: found_binary("/usr/bin/codex"),
            tested_versions: None,
            signs_in: true,
            profiles: vec![HarnessProfileInfo {
                slug: "codex".to_owned(),
                name: Some("Codex Team".to_owned()),
                configured: true,
                enabled: true,
                binary: found_binary("/usr/bin/codex"),
                instructions: None,
                continuation_key: Some("codex:/home/me/.codex".to_owned()),
                billing_account: Some("acct-codex".to_owned()),
            }],
        },
    ];
    let models: Vec<ModelInfo> = (1..=18)
        .map(|idx| ModelInfo {
            id: format!("model-{idx:02}"),
            name: format!("Model {idx:02}"),
            description: None,
            effort_levels: None,
            default_effort: None,
            hidden: false,
            favorite: false,
            custom: false,
        })
        .collect();
    steady.respond_with(move |body, _| match body {
        RequestBody::ViewActivity { .. } => Some(Outcome::Result(ResponseBody::ViewActivityNoted)),
        RequestBody::ViewClose { .. } => Some(Outcome::Result(ResponseBody::ViewClosed)),
        RequestBody::HarnessList => Some(Outcome::Result(ResponseBody::HarnessList {
            harnesses: harnesses.clone(),
        })),
        RequestBody::ModelList { profile, .. } => Some(Outcome::Result(ResponseBody::ModelList {
            profile: profile.clone(),
            models: models.clone(),
            default_model: Some("model-01".to_owned()),
            read_at: None,
            error: None,
        })),
        RequestBody::ThreadSetOptions { thread_id, .. } => {
            Some(Outcome::Result(ResponseBody::ThreadOptionsSet {
                thread: Box::new(a_thread(thread_id.as_str(), CWD, Some("Fix the build"))),
            }))
        }
        _ => None,
    });
    steady.upsert_index_record("project", "stead", json!({ "path": CWD, "title": "stead" }));
    steady.upsert_index_record(
        "thread",
        THREAD,
        json!({
            "cwd": CWD,
            "title": "Fix the build",
            "profile": "claude",
            "harness": "claude",
            "access_level": "supervised",
            "plan_mode": false,
            "state": "idle",
            "project_id": "stead",
            "empty": false,
            "updated_at": "2026-12-24T12:00:00.000Z"
        }),
    );
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.resize(Size::new(60, 20));
    driver.wait_for(is_snapshot);

    driver.key(control('o'));
    wait_for_metadata(&mut driver, &steady);
    driver.key(KeyCode::Enter); // Profile editor
    for _ in 0..14 {
        driver.key(KeyCode::Down);
    }
    let screen = driver.screen();
    let rows: Vec<&str> = screen.lines().collect();
    assert!(
        rows[2].contains('›'),
        "query row should stay pinned:\n{screen}"
    );
    assert_eq!(driver.cursor().map(|(pos, _)| pos.y), Some(2));
    assert_shows(&driver, "Continues by Handoff");
    assert_shows(&driver, "Drops model, effort and model options");
    assert_shows(&driver, "Drops speed");
    assert_shows(&driver, "Codex Team");

    // Clicking the scrolled `codex` row resolves through pinned hit-testing.
    click_on(&mut driver, "Codex Team");
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadSetOptions { options, .. }
                if options.profile.as_deref() == Some("codex")
        )
    });

    // Model editor also keeps its query prompt and cursor pinned when scrolled.
    driver.key(KeyCode::Down); // Model
    driver.key(KeyCode::Enter);
    for _ in 0..18 {
        driver.key(KeyCode::Down);
    }
    let model_screen = driver.screen();
    let model_rows: Vec<&str> = model_screen.lines().collect();
    assert!(
        model_rows[2].contains('›'),
        "model query row should stay pinned:\n{model_screen}"
    );
    assert_eq!(driver.cursor().map(|(pos, _)| pos.y), Some(2));
    assert_shows(&driver, "Model 18");
}

#[test]
fn effort_editor_populates_known_and_empty_levels_when_model_list_arrives() {
    let steady = FakeSteady::new();
    let mut driver = open_with_record(
        &steady,
        json!({
            "cwd": CWD,
            "title": "Fix the build",
            "profile": "claude",
            "harness": "claude",
            "model": "model-known",
            "effort": "medium",
            "access_level": "supervised",
            "plan_mode": false,
            "state": "idle",
            "project_id": "stead",
            "empty": false,
            "updated_at": "2026-12-24T12:00:00.000Z"
        }),
    );

    // Open Thread options and enter Effort while `ModelList` is still in flight.
    driver.key(control('o'));
    driver.key(KeyCode::Down); // Model
    driver.key(KeyCode::Down); // Effort
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Effort levels unknown");

    driver.wait_for(|e| {
        matches!(
            e,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ModelList { .. }),
                ..
            }
        )
    });
    assert_hides(&driver, "Effort levels unknown");
    assert_shows(&driver, "low");
    assert_shows(&driver, "medium");
    assert_shows(&driver, "high");

    // Typing an unlisted effort cannot be submitted once levels are known.
    type_text(&mut driver, "bogus");
    assert_shows(&driver, "No matching effort levels");
    driver.key(KeyCode::Enter);
    assert!(
        !asked(&steady)
            .iter()
            .any(|body| matches!(body, RequestBody::ThreadSetOptions { .. }))
    );

    for _ in 0..5 {
        driver.key(KeyCode::Backspace);
    }
    type_text(&mut driver, "high");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadSetOptions { options, .. }
                if options.effort.as_deref() == Some("high")
        )
    });

    // When `ModelList` returns `Some([])`, the open Effort editor rejects unlisted input too.
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    log.append([user("m1", "Hello"), started(), completed("f1")]);
    let harnesses = harness_fixture();
    steady.respond_with(move |body, _| match body {
        RequestBody::ViewActivity { .. } => Some(Outcome::Result(ResponseBody::ViewActivityNoted)),
        RequestBody::ViewClose { .. } => Some(Outcome::Result(ResponseBody::ViewClosed)),
        RequestBody::HarnessList => Some(Outcome::Result(ResponseBody::HarnessList {
            harnesses: harnesses.clone(),
        })),
        RequestBody::ModelList { profile, .. } => Some(Outcome::Result(ResponseBody::ModelList {
            profile: profile.clone(),
            models: vec![ModelInfo {
                id: "model-no-effort".to_owned(),
                name: "No Effort Model".to_owned(),
                description: None,
                effort_levels: Some(Vec::new()),
                default_effort: None,
                hidden: false,
                favorite: false,
                custom: false,
            }],
            default_model: Some("model-no-effort".to_owned()),
            read_at: None,
            error: None,
        })),
        RequestBody::ThreadSetOptions { thread_id, .. } => {
            Some(Outcome::Result(ResponseBody::ThreadOptionsSet {
                thread: Box::new(a_thread(thread_id.as_str(), CWD, Some("Fix the build"))),
            }))
        }
        _ => None,
    });
    steady.upsert_index_record("project", "stead", json!({ "path": CWD, "title": "stead" }));
    steady.upsert_index_record(
        "thread",
        THREAD,
        json!({
            "cwd": CWD,
            "title": "Fix the build",
            "profile": "claude",
            "harness": "claude",
            "model": "model-no-effort",
            "effort": "medium",
            "access_level": "supervised",
            "plan_mode": false,
            "state": "idle",
            "project_id": "stead",
            "empty": false,
            "updated_at": "2026-12-24T12:00:00.000Z"
        }),
    );
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    driver.key(control('o'));
    driver.key(KeyCode::Down); // Model
    driver.key(KeyCode::Down); // Effort
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Effort levels unknown");
    driver.wait_for(|e| {
        matches!(
            e,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ModelList { .. }),
                ..
            }
        )
    });
    assert_shows(&driver, "This model takes no effort level");
    type_text(&mut driver, "high");
    assert_shows(&driver, "No matching effort levels");
    driver.key(KeyCode::Enter);
    assert!(
        !asked(&steady)
            .iter()
            .any(|body| matches!(body, RequestBody::ThreadSetOptions { .. }))
    );
}

#[test]
fn shift_tab_exits_plan_mode_on_plan_only_acp_capabilities() {
    let steady = FakeSteady::new();
    let mut driver = open_with_record(
        &steady,
        json!({
            "cwd": CWD,
            "title": "ACP thread",
            "profile": "claude",
            "harness": "acp",
            "access_level": "full_access",
            "plan_mode": false,
            "capabilities": ["full_access", "plan_mode"],
            "state": "idle",
            "project_id": "stead",
            "empty": false,
            "updated_at": "2026-12-24T12:00:00.000Z"
        }),
    );

    driver.key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadSetOptions { options, .. } if options.plan_mode == Some(true)
        )
    });
    driver.wait_for(is_response);

    steady.upsert_index_record(
        "thread",
        THREAD,
        json!({
            "cwd": CWD,
            "title": "ACP thread",
            "profile": "claude",
            "harness": "acp",
            "access_level": "full_access",
            "plan_mode": true,
            "capabilities": ["full_access", "plan_mode"],
            "state": "idle",
            "project_id": "stead",
            "empty": false,
            "updated_at": "2026-12-24T12:00:00.000Z"
        }),
    );
    driver.wait_for(is_index_change);

    driver.key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadSetOptions { options, .. } if options.plan_mode == Some(false)
        )
    });
}
