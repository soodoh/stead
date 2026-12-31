//! Pure golden tests for click routing and fake-Steady tests for live clicks, startup pending
//! clicks, terminal raising, and `CLICKS_CAPABILITY` gating.

mod common;

use std::collections::BTreeMap;

use common::app_driver::{AppDriver, SteadTui};
use common::fake_steady::{ENVIRONMENT_ID, FakeSteady};
use common::open_thread::{create, started, text, user};
use ratatui::crossterm::event::KeyCode;
use serde_json::{Value, json};
use stead_cli::cli::{Cli, run_parsed};
use stead_cli::click_routing::{ClickAction, ClickTarget, RoutingContext, route_click};
use stead_cli::config::{ClientState, View};
use stead_cli::connect::{EnvironmentName, LocalConnectConfig};
use stead_client::ClientEvent;
use stead_protocol::Ulid;
use stead_protocol::notification::{CLICKS_CAPABILITY, NotificationClicked, NotificationObject};
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::thread::RunId;
use stead_protocol::thread_log::{Entry, ItemId, ThreadId};

type Driver = AppDriver<SteadTui>;

fn entries(bodies: impl IntoIterator<Item = Value>) -> Vec<Entry> {
    bodies
        .into_iter()
        .enumerate()
        .map(|(i, body)| {
            let is_message = body["item"]["type"] == "user_message";
            serde_json::from_value(json!({
                "seq": i as u64 + 1,
                "timestamp": "2026-12-24T10:00:01.000Z",
                "turn_id": (!is_message).then_some("turn-1"),
                "body": body,
            }))
            .unwrap()
        })
        .collect()
}

fn env_id() -> Ulid {
    ENVIRONMENT_ID.parse().unwrap()
}

fn thread_view(id: &str) -> View {
    View::Thread {
        environment_id: env_id(),
        thread_id: ThreadId::new(id),
    }
}

fn a_steady() -> FakeSteady {
    let steady = FakeSteady::new();
    steady.respond_with(|body, _| match body {
        RequestBody::ViewActivity { .. } => Some(Outcome::Result(ResponseBody::ViewActivityNoted)),
        RequestBody::ViewClose { .. } => Some(Outcome::Result(ResponseBody::ViewClosed)),
        _ => None,
    });
    steady.upsert_index_record(
        "project",
        "stead",
        json!({ "path": "/work/stead", "title": "stead" }),
    );
    steady.upsert_index_record(
        "thread",
        "default",
        json!({
            "cwd": "/work/stead",
            "title": "Default thread",
            "profile": "claude",
            "state": "idle",
            "project_id": "stead",
            "updated_at": "2026-12-24T11:50:00.000Z",
        }),
    );
    steady.upsert_index_record(
        "thread",
        "target",
        json!({
            "cwd": "/work/stead",
            "title": "Target thread",
            "profile": "claude",
            "state": "waiting_on_user",
            "project_id": "stead",
            "updated_at": "2026-12-24T10:00:00.000Z",
        }),
    );
    steady.append_thread_log(
        &ThreadId::new("default"),
        entries([user("d1", "Hi"), started()]),
    );
    steady.append_thread_log(
        &ThreadId::new("target"),
        entries([
            user("m1", "Deploy"),
            started(),
            create(
                "req-42",
                json!({
                    "type": "approval_request",
                    "request_id": "h-42",
                    "tool_name": "Bash",
                    "tool_kind": "command",
                    "input": { "command": "git push --tags" },
                    "title": "git push --tags",
                    "can_always_allow": true,
                }),
            ),
            text("r1", "assistant_message", "Waiting"),
        ]),
    );
    steady
}

fn start(steady: &FakeSteady) -> Driver {
    let mut driver = AppDriver::new(
        SteadTui::on_device("/work/stead", ClientState::default()),
        steady.tui_client(),
    );
    driver.tick();
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexSnapshot { .. }));
    driver
}

fn answered_nothing(steady: &FakeSteady) -> bool {
    steady.requests().iter().all(|req| {
        matches!(
            req.body,
            RequestBody::Subscribe { .. }
                | RequestBody::Unsubscribe { .. }
                | RequestBody::ViewActivity { .. }
                | RequestBody::ViewClose { .. }
                | RequestBody::ThreadMarkRead { .. }
                | RequestBody::SettingsSchema
                | RequestBody::SettingsText
        )
    })
}

fn at_cursor(driver: &mut Driver) -> String {
    driver.key(KeyCode::Char('y'));
    driver.app().copied.borrow().last().unwrap().clone()
}

#[test]
fn route_click_golden_cases() {
    let env = env_id();
    let open_default = RoutingContext {
        open_view: Some(thread_view("default")),
        run_needs_you: BTreeMap::from([((env, RunId::new("run-1")), "ny-run-1".to_owned())]),
    };
    let open_target = RoutingContext {
        open_view: Some(thread_view("target")),
        run_needs_you: open_default.run_needs_you.clone(),
    };
    let open_needs_you = RoutingContext {
        open_view: Some(View::NeedsYou),
        run_needs_you: open_default.run_needs_you.clone(),
    };

    // Thread click opens when not open, focuses when already open, carrying request_id.
    let thread_click = ClickTarget::Thread {
        environment_id: env,
        thread_id: ThreadId::new("target"),
        request_id: Some(ItemId::new("req-42")),
    };
    assert_eq!(
        route_click(Some(&thread_click), &open_default),
        ClickAction::OpenThread {
            environment_id: env,
            thread_id: ThreadId::new("target"),
            request_id: Some(ItemId::new("req-42")),
        }
    );
    assert_eq!(
        route_click(Some(&thread_click), &open_target),
        ClickAction::FocusThread {
            environment_id: env,
            thread_id: ThreadId::new("target"),
            request_id: Some(ItemId::new("req-42")),
        }
    );

    // Needs you item opens or focuses Needs you View.
    let needs_you_click = ClickTarget::NeedsYou {
        environment_id: env,
        item_id: "settings_error".to_owned(),
    };
    assert_eq!(
        route_click(Some(&needs_you_click), &open_default),
        ClickAction::OpenNeedsYou {
            item_id: Some("settings_error".to_owned()),
        }
    );
    assert_eq!(
        route_click(Some(&needs_you_click), &open_needs_you),
        ClickAction::FocusNeedsYou {
            item_id: Some("settings_error".to_owned()),
        }
    );

    // Run click resolves its Needs you entry from the click or the index mapping.
    let run_without_key = ClickTarget::Run {
        environment_id: env,
        run_id: RunId::new("run-1"),
        needs_you_id: None,
    };
    assert_eq!(
        route_click(Some(&run_without_key), &open_default),
        ClickAction::OpenNeedsYou {
            item_id: Some("ny-run-1".to_owned()),
        }
    );
    let run_with_key = ClickTarget::Run {
        environment_id: env,
        run_id: RunId::new("run-1"),
        needs_you_id: Some("explicit".to_owned()),
    };
    assert_eq!(
        route_click(Some(&run_with_key), &open_needs_you),
        ClickAction::FocusNeedsYou {
            item_id: Some("explicit".to_owned()),
        }
    );

    // Remote summary click opens the Environment-scoped Thread picker.
    let summary = ClickTarget::RemoteSummary {
        environment: EnvironmentName::Named("vps".to_owned()),
    };
    assert_eq!(
        route_click(Some(&summary), &open_default),
        ClickAction::OpenThreadPicker {
            environment: EnvironmentName::Named("vps".to_owned()),
        }
    );

    // Unsupported object from a newer Steady produces no action.
    assert_eq!(route_click(None, &open_default), ClickAction::None);
    let unsupported = NotificationClicked {
        object: serde_json::from_value(json!({ "type": "future" })).unwrap(),
        needs_you_id: None,
        activation_token: Some("tok".to_owned()),
    };
    assert_eq!(ClickTarget::from_protocol(&unsupported, env), None);
}

#[test]
fn live_clicks_focus_threads_needs_you_runs_and_remote_picker_without_answering() {
    let steady = a_steady();
    steady.upsert_index_record(
        "needs_you",
        "settings_error",
        json!({
            "kind": "settings_error",
            "title": "Invalid steady.toml",
            "summary": "bad key",
            "created_at": "2026-12-24T10:00:00.000Z"
        }),
    );
    steady.upsert_index_record(
        "needs_you",
        "ny-run-1",
        json!({
            "kind": "run_failed",
            "title": "Nightly deploy failed",
            "run_id": "run-1",
            "created_at": "2026-12-24T10:01:00.000Z"
        }),
    );
    let mut driver = start(&steady);
    assert!(driver.screen().contains("Default thread"));

    // Thread click with needs_you_id opens the Thread, focuses the request, raises terminal, and
    // never answers the approval.
    steady.send_notification_clicked(NotificationClicked {
        object: NotificationObject::Thread {
            thread_id: ThreadId::new("target"),
        },
        needs_you_id: Some("req-42".to_owned()),
        activation_token: Some("tok-thread".to_owned()),
    });
    driver.wait_for(|event| matches!(event, ClientEvent::NotificationClicked { .. }));
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogSnapshot { .. }));
    assert!(driver.screen().contains("Target thread"));
    assert!(at_cursor(&mut driver).contains("git push --tags"));
    assert_eq!(driver.raised(), vec![Some("tok-thread".to_owned())]);
    assert!(answered_nothing(&steady));

    // Needs you click opens Needs you with the item selected, without answering.
    steady.send_notification_clicked(NotificationClicked {
        object: NotificationObject::NeedsYou {
            item_id: "settings_error".to_owned(),
        },
        needs_you_id: Some("settings_error".to_owned()),
        activation_token: Some("tok-ny".to_owned()),
    });
    driver.wait_for(|event| matches!(event, ClientEvent::NotificationClicked { .. }));
    let screen = driver.screen();
    assert!(screen.contains("stead / Needs you"), "{screen}");
    assert!(screen.contains("Invalid steady.toml"), "{screen}");
    assert_eq!(
        driver.raised(),
        vec![Some("tok-thread".to_owned()), Some("tok-ny".to_owned())]
    );
    assert!(answered_nothing(&steady));

    // Run click selects the Run's Needs you entry resolved from the Environment index.
    steady.send_notification_clicked(NotificationClicked {
        object: NotificationObject::Run {
            run_id: RunId::new("run-1"),
        },
        needs_you_id: None,
        activation_token: None,
    });
    driver.wait_for(|event| matches!(event, ClientEvent::NotificationClicked { .. }));
    let screen = driver.screen();
    assert!(screen.contains("Nightly deploy failed"), "{screen}");
    assert!(answered_nothing(&steady));

    // Remote summary click opens the Thread picker scoped to that Environment.
    driver.handle_click_target(
        ClickTarget::RemoteSummary {
            environment: EnvironmentName::Named("vps".to_owned()),
        },
        Some("tok-vps".to_owned()),
    );
    let screen = driver.screen();
    assert!(screen.contains("Threads (vps)"), "{screen}");
    assert!(answered_nothing(&steady));
}

#[test]
fn pending_click_opens_target_view_ahead_of_normal_startup_rules() {
    let steady = a_steady();
    steady.set_pending_click(NotificationClicked {
        object: NotificationObject::Thread {
            thread_id: ThreadId::new("target"),
        },
        needs_you_id: Some("req-42".to_owned()),
        activation_token: Some("tok-startup".to_owned()),
    });

    // Normal startup would open "Default thread" (newer), but the pending click wins.
    let mut driver = start(&steady);
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogSnapshot { .. }));
    assert!(driver.screen().contains("Target thread"));
    assert!(at_cursor(&mut driver).contains("git push --tags"));
    assert_eq!(driver.raised(), vec![Some("tok-startup".to_owned())]);
    assert!(answered_nothing(&steady));
}

#[test]
fn cli_commands_omit_clicks_capability_so_they_never_consume_pending_clicks() {
    let scratch = common::Scratch::new("cli-no-clicks");
    let socket = scratch.socket();
    let steady = FakeSteady::listen(socket.clone(), stead_cli::build::current());
    steady.respond_with(|body, _| match body {
        RequestBody::ThreadList => Some(Outcome::Result(ResponseBody::ThreadList {
            threads: Vec::new(),
        })),
        _ => None,
    });
    steady.set_pending_click(NotificationClicked {
        object: NotificationObject::Thread {
            thread_id: ThreadId::new("target"),
        },
        needs_you_id: None,
        activation_token: None,
    });

    let cli = <Cli as clap::Parser>::try_parse_from(["stead", "thread", "list"]).unwrap();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let status = run_parsed(
        &cli,
        LocalConnectConfig::from_env().with_socket_path(socket),
        &mut stdout,
        &mut stderr,
    );
    assert_eq!(
        status.code(),
        0,
        "stderr: {}",
        String::from_utf8_lossy(&stderr)
    );

    let caps = steady.hello_capabilities();
    assert_eq!(caps.len(), 1);
    assert!(!caps[0].contains(CLICKS_CAPABILITY));
}
