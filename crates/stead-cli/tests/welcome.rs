//! Seam 1 tests of the welcome wizard against a scripted fake Steady: `insta` snapshots at
//! 120×40, 80×24, and 60×20 covering all three steps, plus sign-in Terminal open and re-read,
//! per-Harness Migration progress, Project root preview/save, directory picker, clone, skip,
//! back, re-run, and `welcome_done` persistence.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::FakeSteady;
use common::open_thread::{assert_hides, assert_shows, control, type_text};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};
use stead_cli::app::DirEntry;
use stead_cli::config::ClientState;
use stead_client::ClientEvent;
use stead_protocol::harness::{HarnessBinary, HarnessInfo, HarnessProfileInfo};
use stead_protocol::migration::{
    LeftOutSession, MigrationReport, MigrationSource, MissingContent, T3OverlayReport, T3Problem,
};
use stead_protocol::project::{Project, ProjectId};
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::settings::{SettingsEdit, SettingsRevision, SettingsScope};
use stead_protocol::terminal::{TerminalEndReason, TerminalId, TerminalSize};

type Driver = AppDriver<SteadTui>;

const SIGN_IN_TERM: &str = "term-sign-in";
const HOME: &str = "/home/owner";

fn harnesses() -> Vec<HarnessInfo> {
    let claude_bin = HarnessBinary::Found {
        path: "/usr/bin/claude".to_owned(),
        version: Some("2.1.354".to_owned()),
        tested: true,
    };
    let pi_bin = HarnessBinary::Found {
        path: "/usr/bin/pi".to_owned(),
        version: Some("0.9.0".to_owned()),
        tested: false,
    };
    let agy_bin = HarnessBinary::Found {
        path: "/usr/bin/agy".to_owned(),
        version: None,
        tested: false,
    };
    let gemini_bin = HarnessBinary::Missing {
        looked_for: Some("gemini".to_owned()),
    };
    let acp_bin = HarnessBinary::Missing { looked_for: None };

    vec![
        HarnessInfo {
            id: "claude".to_owned(),
            name: "Claude Code".to_owned(),
            binary: claude_bin.clone(),
            tested_versions: Some("2.1.350 to 2.1.360".to_owned()),
            signs_in: true,
            profiles: vec![
                HarnessProfileInfo {
                    slug: "claude".to_owned(),
                    name: None,
                    configured: false,
                    enabled: true,
                    binary: claude_bin.clone(),
                    instructions: None,
                    continuation_key: None,
                    billing_account: None,
                },
                HarnessProfileInfo {
                    slug: "claude-work".to_owned(),
                    name: Some("Work".to_owned()),
                    configured: true,
                    enabled: true,
                    binary: claude_bin,
                    instructions: None,
                    continuation_key: None,
                    billing_account: None,
                },
            ],
        },
        HarnessInfo {
            id: "pi".to_owned(),
            name: "pi".to_owned(),
            binary: pi_bin.clone(),
            tested_versions: Some("0.8.0 to 0.8.5".to_owned()),
            signs_in: true,
            profiles: vec![HarnessProfileInfo {
                slug: "pi".to_owned(),
                name: None,
                configured: false,
                enabled: true,
                binary: pi_bin,
                instructions: None,
                continuation_key: None,
                billing_account: None,
            }],
        },
        HarnessInfo {
            id: "agy".to_owned(),
            name: "Antigravity".to_owned(),
            binary: agy_bin.clone(),
            tested_versions: None,
            signs_in: true,
            profiles: vec![HarnessProfileInfo {
                slug: "agy".to_owned(),
                name: None,
                configured: false,
                enabled: true,
                binary: agy_bin,
                instructions: None,
                continuation_key: None,
                billing_account: None,
            }],
        },
        HarnessInfo {
            id: "gemini".to_owned(),
            name: "Gemini CLI".to_owned(),
            binary: gemini_bin.clone(),
            tested_versions: None,
            signs_in: false,
            profiles: vec![HarnessProfileInfo {
                slug: "gemini".to_owned(),
                name: None,
                configured: false,
                enabled: true,
                binary: gemini_bin,
                instructions: None,
                continuation_key: None,
                billing_account: None,
            }],
        },
        HarnessInfo {
            id: "acp".to_owned(),
            name: "Generic ACP".to_owned(),
            binary: acp_bin.clone(),
            tested_versions: None,
            signs_in: false,
            profiles: vec![HarnessProfileInfo {
                slug: "acp".to_owned(),
                name: None,
                configured: false,
                enabled: true,
                binary: acp_bin,
                instructions: None,
                continuation_key: None,
                billing_account: None,
            }],
        },
    ]
}

fn migration_report_for(harness: &str) -> MigrationReport {
    let overlay = T3OverlayReport::Used {
        problems: vec![T3Problem {
            problem: "missing project".to_owned(),
            count: 1,
        }],
    };
    let source = match harness {
        "claude" => MigrationSource {
            harness: "claude".to_owned(),
            home: format!("{HOME}/.claude"),
            profile: "claude".to_owned(),
            sessions: 8,
            new_threads: 5,
            new_projects: 2,
            records_appended: 14,
            duplicates_collapsed: 2,
            being_written: 1,
            empty: 1,
            flagged: Vec::new(),
            skipped: vec![LeftOutSession {
                session_id: "s-orphan".to_owned(),
                reason: "parent gone".to_owned(),
            }],
            missing_content: vec![MissingContent {
                thread_id: "t3-old".to_owned(),
                title: "Old build".to_owned(),
            }],
            failed: None,
        },
        "agy" => MigrationSource {
            harness: "agy".to_owned(),
            home: format!("{HOME}/.gemini/antigravity-cli"),
            profile: "agy".to_owned(),
            sessions: 3,
            new_threads: 2,
            new_projects: 1,
            records_appended: 0,
            duplicates_collapsed: 0,
            being_written: 0,
            empty: 0,
            flagged: vec![LeftOutSession {
                session_id: "agy-no-tx".to_owned(),
                reason: "it has no transcript".to_owned(),
            }],
            skipped: Vec::new(),
            missing_content: Vec::new(),
            failed: None,
        },
        other => MigrationSource {
            harness: other.to_owned(),
            home: format!("{HOME}/.{other}"),
            profile: other.to_owned(),
            sessions: 0,
            new_threads: 0,
            new_projects: 0,
            records_appended: 0,
            duplicates_collapsed: 0,
            being_written: 0,
            empty: 0,
            flagged: Vec::new(),
            skipped: Vec::new(),
            missing_content: Vec::new(),
            failed: None,
        },
    };
    MigrationReport {
        overlay,
        sources: vec![source],
    }
}

fn start_wizard(steady: &FakeSteady) -> Driver {
    let tui = SteadTui::on_device(HOME, ClientState::default())
        .with_home(HOME)
        .with_welcome(true)
        .with_root_scanner(|path, depth| {
            if path.ends_with("/Projects") || path == "~/Projects" {
                let mut repos = vec!["api".to_owned(), "stead".to_owned()];
                if depth >= 2 {
                    repos.push("oss/ratatui".to_owned());
                }
                if depth >= 3 {
                    repos.push("oss/deep/tool".to_owned());
                }
                Ok(repos)
            } else {
                Err(format!("cannot read `{path}`"))
            }
        })
        .with_dir_lister(|path| {
            if path == "/home" {
                Err("permission denied".to_owned())
            } else if path == HOME {
                Ok(vec![
                    DirEntry {
                        name: "Projects".to_owned(),
                        path: format!("{HOME}/Projects"),
                        is_git_repo: false,
                    },
                    DirEntry {
                        name: "notes-repo".to_owned(),
                        path: format!("{HOME}/notes-repo"),
                        is_git_repo: true,
                    },
                ])
            } else {
                Ok(vec![DirEntry {
                    name: "stead".to_owned(),
                    path: format!("{HOME}/Projects/stead"),
                    is_git_repo: true,
                }])
            }
        });
    let mut driver = AppDriver::new(tui, steady.client());
    driver.tick();
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexSnapshot { .. }));
    driver
}

fn wait_result(driver: &mut Driver, predicate: impl Fn(&ResponseBody) -> bool) {
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(body),
                ..
            } if predicate(body)
        )
    });
}

fn wait_error(driver: &mut Driver, code: ErrorCode) {
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Error(error),
                ..
            } if error.code == code
        )
    });
}

fn install_settings(steady: &FakeSteady, initial_text: &str) -> Arc<Mutex<(u32, String)>> {
    let file = Arc::new(Mutex::new((1u32, initial_text.to_owned())));
    let file_ref = Arc::clone(&file);
    steady.respond_with(move |body, _| match body {
        RequestBody::SettingsText => {
            let (rev, text) = file_ref.lock().unwrap().clone();
            Some(Outcome::Result(ResponseBody::SettingsText {
                revision: SettingsRevision::new(format!("r{rev}")),
                text,
            }))
        }
        RequestBody::SettingsEdit { .. } => {
            let mut guard = file_ref.lock().unwrap();
            guard.0 += 1;
            let rev = guard.0;
            Some(Outcome::Result(ResponseBody::SettingsWritten {
                revision: SettingsRevision::new(format!("r{rev}")),
            }))
        }
        _ => None,
    });
    file
}

fn seed_terminal(steady: &FakeSteady, id: &str, state: Value) {
    steady.upsert_index_record(
        "terminal",
        id,
        json!({
            "kind": "sign_in",
            "title": "Sign in",
            "cwd": HOME,
            "state": state,
            "attachable": true,
            "output_count": 0,
            "bell_count": 0,
        }),
    );
}

#[test]
fn step_1_harnesses_snapshots_and_sign_in_rereads_on_exit_and_prefix_x() {
    let steady = FakeSteady::new();
    let list_calls = Arc::new(Mutex::new(0usize));
    let calls_ref = Arc::clone(&list_calls);
    steady.respond_with(move |body, _| match body {
        RequestBody::HarnessList => {
            *calls_ref.lock().unwrap() += 1;
            Some(Outcome::Result(ResponseBody::HarnessList {
                harnesses: harnesses(),
            }))
        }
        RequestBody::ProfileSignIn { profile } if profile == "agy" => {
            Some(Outcome::Error(RequestError::new(
                ErrorCode::SignInUnsupported,
                "business agy profiles do not support sign-in",
            )))
        }
        RequestBody::ProfileSignIn { .. } => {
            Some(Outcome::Result(ResponseBody::ProfileSignInStarted {
                terminal_id: TerminalId::new(SIGN_IN_TERM),
            }))
        }
        _ => None,
    });

    let mut driver = start_wizard(&steady);
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::HarnessList { .. })
    });
    assert_eq!(*list_calls.lock().unwrap(), 1);
    assert_shows(&driver, "Claude Code");
    assert_shows(&driver, "[tested]");
    assert_shows(&driver, "[untested]");
    assert_shows(&driver, "version unknown");
    assert_shows(&driver, "missing (gemini)");
    assert_app_snapshots!(driver, "step1_harnesses");

    // Cycle to `claude-work`, sign in, let the terminal end naturally -> re-reads `harness_list`.
    driver.key(KeyCode::Char('p'));
    assert_shows(&driver, "claude-work");
    steady.seed_terminal(
        &TerminalId::new(SIGN_IN_TERM),
        TerminalSize::new(120, 39).unwrap(),
        "Login> ",
    );
    driver.key(KeyCode::Char('i'));
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::ProfileSignInStarted { .. })
    });
    driver.wait_for(|e| matches!(e, ClientEvent::TerminalAttached { .. }));
    assert_shows(&driver, "Sign in: claude-work");
    let requests = steady.requests();
    assert!(requests.iter().any(|r| matches!(
        &r.body,
        RequestBody::ProfileSignIn { profile } if profile == "claude-work"
    )));

    seed_terminal(&steady, SIGN_IN_TERM, json!({ "type": "running" }));
    driver.wait_for(|e| matches!(e, ClientEvent::EnvironmentIndexChange { .. }));
    steady.end_terminal(
        &TerminalId::new(SIGN_IN_TERM),
        TerminalEndReason::Exited { code: 0 },
    );
    driver.wait_for(|e| matches!(e, ClientEvent::EnvironmentIndexChange { .. }));
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::HarnessList { .. })
    });
    assert_eq!(*list_calls.lock().unwrap(), 2);

    // On `prefix x`, waits until the Terminal index record ends before re-reading `harness_list`.
    seed_terminal(&steady, SIGN_IN_TERM, json!({ "type": "running" }));
    driver.wait_for(|e| matches!(e, ClientEvent::EnvironmentIndexChange { .. }));
    driver.key(KeyCode::Char('i'));
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::ProfileSignInStarted { .. })
    });
    driver.wait_for(|e| matches!(e, ClientEvent::TerminalAttached { .. }));
    driver.key(control(' '));
    driver.key(KeyCode::Char('x'));
    assert_eq!(
        *list_calls.lock().unwrap(),
        2,
        "must wait for index record to end"
    );
    steady.end_terminal(&TerminalId::new(SIGN_IN_TERM), TerminalEndReason::Closed);
    driver.wait_for(|e| matches!(e, ClientEvent::EnvironmentIndexChange { .. }));
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::HarnessList { .. })
    });
    assert_eq!(*list_calls.lock().unwrap(), 3);

    // Sign-in refusal surfaces the error message clearly.
    driver.key(KeyCode::Char('j')); // pi
    driver.key(KeyCode::Char('j')); // agy
    driver.key(KeyCode::Char('i'));
    wait_error(&mut driver, ErrorCode::SignInUnsupported);
    assert_shows(&driver, "business agy profiles do not support sign-in");

    // Non-sign-in Harness hides Sign in hint.
    driver.key(KeyCode::Char('j')); // gemini
    assert_hides(&driver, "sign in");
}

#[test]
fn step_2_migration_dry_run_selection_progress_and_final_report() {
    let steady = FakeSteady::new();
    let seen_runs = Arc::new(Mutex::new(Vec::<(Vec<String>, bool, bool)>::new()));
    let runs_ref = Arc::clone(&seen_runs);
    steady.respond_with(move |body, _| match body {
        RequestBody::HarnessList => Some(Outcome::Result(ResponseBody::HarnessList {
            harnesses: harnesses(),
        })),
        RequestBody::MigrationRun {
            harnesses,
            t3_overlay,
            dry_run,
        } => {
            runs_ref
                .lock()
                .unwrap()
                .push((harnesses.clone(), *t3_overlay, *dry_run));
            let name = harnesses.first().map(String::as_str).unwrap_or("claude");
            Some(Outcome::Result(ResponseBody::MigrationRan {
                dry_run: *dry_run,
                report: migration_report_for(name),
            }))
        }
        _ => None,
    });

    let mut driver = start_wizard(&steady);
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::HarnessList { .. })
    });
    // Skip Step 1 -> Step 2 (runs per-Harness dry run sequentially).
    driver.key(KeyCode::Char('s'));
    assert_shows(&driver, "Dry run 0/7");
    for _ in 0..7 {
        wait_result(&mut driver, |b| {
            matches!(b, ResponseBody::MigrationRan { dry_run: true, .. })
        });
    }
    assert_shows(&driver, "T3 store: supported (used, 1 problem(s))");
    assert_shows(&driver, "8s 5t 2p");
    assert_shows(&driver, "3s 2t 1p");
    assert_shows(&driver, "1 flag");
    assert_app_snapshots!(driver, "step2_migration_dry_run");

    // Run real Migration for the auto-selected Harnesses (`claude` and `agy`).
    driver.key(KeyCode::Char('m'));
    assert_shows(&driver, "Migrating 0/2");
    for _ in 0..2 {
        wait_result(&mut driver, |b| {
            matches!(b, ResponseBody::MigrationRan { dry_run: false, .. })
        });
    }
    assert_shows(&driver, "Migration complete");
    assert_app_snapshots!(driver, "step2_migration_done");

    let runs = seen_runs.lock().unwrap();
    assert_eq!(runs.len(), 9, "7 dry-runs + 2 real runs: {runs:#?}");
    assert!(runs[..7].iter().all(|(_, overlay, dry)| *overlay && *dry));
    assert_eq!(runs[7], (vec!["claude".to_owned()], true, false));
    assert_eq!(runs[8], (vec!["agy".to_owned()], true, false));
}

#[test]
fn step_3_projects_root_preview_save_add_clone_and_finish() {
    let steady = FakeSteady::new();
    let _settings = install_settings(&steady, "");
    steady.respond_with(|body, _| match body {
        RequestBody::HarnessList => Some(Outcome::Result(ResponseBody::HarnessList {
            harnesses: harnesses(),
        })),
        RequestBody::MigrationRun {
            harnesses, dry_run, ..
        } => {
            let name = harnesses.first().map(String::as_str).unwrap_or("claude");
            Some(Outcome::Result(ResponseBody::MigrationRan {
                dry_run: *dry_run,
                report: migration_report_for(name),
            }))
        }
        RequestBody::ThreadList => Some(Outcome::Result(ResponseBody::ThreadList {
            threads: Vec::new(),
        })),
        RequestBody::ProjectAdd { path, .. } => Some(Outcome::Result(ResponseBody::ProjectAdded {
            project: Project {
                id: ProjectId::new("p-added"),
                path: path.clone(),
                title: Some("notes-repo".to_owned()),
                found_by_root: false,
                missing: false,
                remote_url: None,
            },
        })),
        RequestBody::ProjectClone { source, .. } => {
            Some(Outcome::Result(ResponseBody::ProjectCloned {
                project: Project {
                    id: ProjectId::new("p-cloned"),
                    path: format!("{HOME}/Projects/stead"),
                    title: Some(source.clone()),
                    found_by_root: false,
                    missing: false,
                    remote_url: None,
                },
            }))
        }
        _ => None,
    });

    let mut driver = start_wizard(&steady);
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::HarnessList { .. })
    });
    // Jump directly to Step 3.
    driver.key(KeyCode::Char('3'));
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::SettingsText { .. })
    });
    assert_shows(&driver, "~/Projects");
    assert_shows(&driver, "Preview (2 repos): api, stead");
    assert_shows(&driver, "notes-repo/");
    assert_shows(&driver, "[git]");
    assert_app_snapshots!(driver, "step3_projects");

    // Raise depth to 2 and save the root via `settings_edit`.
    driver.key(KeyCode::Tab); // RootDepth
    driver.key(KeyCode::Right); // depth 2
    assert_shows(&driver, "Preview (3 repos): api, stead, oss/ratatui");
    driver.key(KeyCode::Enter);
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::SettingsWritten { .. })
    });
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::SettingsText { .. })
    });
    assert_shows(&driver, "Saved Project root ~/Projects (depth 2)");
    assert!(steady.requests().iter().any(|req| {
        matches!(
            &req.body,
            RequestBody::SettingsEdit { edits, .. }
                if edits == &[SettingsEdit::Set {
                    scope: SettingsScope::Environment,
                    key: vec!["projects".to_owned(), "roots".to_owned()],
                    value: json!([{ "path": "~/Projects", "depth": 2 }]),
                }]
        )
    }));

    // Add a git repository from the directory picker.
    driver.key(KeyCode::Tab); // BrowseRepos
    driver.key(KeyCode::Char('j')); // Projects/
    driver.key(KeyCode::Char('j')); // notes-repo/ [git]
    driver.key(KeyCode::Enter);
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::ProjectAdded { .. })
    });
    assert_shows(&driver, "Added Project notes-repo");

    // Clone a repository via `owner/repo` on an empty `steady.toml` (no `project.clone_dir`).
    driver.key(KeyCode::Tab); // CloneSource
    driver.key(KeyCode::Char('e'));
    type_text(&mut driver, "soodoh/stead");
    driver.key(KeyCode::Enter);
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::ProjectCloned { .. })
    });
    assert_shows(&driver, "Cloned Project soodoh/stead");
    assert!(steady.requests().iter().any(|req| matches!(
        &req.body,
        RequestBody::ProjectClone {
            source,
            destination,
            ..
        } if source == "soodoh/stead" && destination.as_deref() == Some("/home/owner/Projects/stead")
    )));

    // Finish marks `welcome_done` in `client-state.json` and proceeds to normal startup.
    assert!(!driver.app().remembered().welcome_done);
    driver.key(KeyCode::Char('f'));
    assert!(driver.app().remembered().welcome_done);
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::ThreadList { .. })
    });
    assert_shows(&driver, "owner");
    assert_shows(&driver, "Command Palette");
}

#[test]
fn directory_picker_clears_stale_entries_on_error() {
    let steady = FakeSteady::new();
    let _settings = install_settings(&steady, "");
    steady.respond_with(|body, _| match body {
        RequestBody::HarnessList => Some(Outcome::Result(ResponseBody::HarnessList {
            harnesses: harnesses(),
        })),
        _ => None,
    });
    let mut driver = start_wizard(&steady);
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::HarnessList { .. })
    });
    driver.key(KeyCode::Char('3'));
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::SettingsText { .. })
    });
    assert_shows(&driver, "notes-repo/");

    driver.key(KeyCode::Tab); // RootDepth
    driver.key(KeyCode::Tab); // BrowseRepos
    driver.key(KeyCode::Char('h')); // /home fails to list
    assert_shows(&driver, "permission denied");
    assert_hides(&driver, "notes-repo/");

    driver.key(KeyCode::Char('j'));
    driver.key(KeyCode::Char('a'));
    assert!(
        !steady
            .requests()
            .iter()
            .any(|req| matches!(req.body, RequestBody::ProjectAdd { .. })),
        "must not send project_add for stale entries after a directory error"
    );
}

#[test]
fn step_3_clone_uses_configured_clone_dir_when_set() {
    let steady = FakeSteady::new();
    let _settings = install_settings(&steady, "[project]\nclone_dir = \"/clones\"\n");
    steady.respond_with(|body, _| match body {
        RequestBody::HarnessList => Some(Outcome::Result(ResponseBody::HarnessList {
            harnesses: harnesses(),
        })),
        RequestBody::ProjectClone { source, .. } => {
            Some(Outcome::Result(ResponseBody::ProjectCloned {
                project: Project {
                    id: ProjectId::new("p-cloned"),
                    path: "/clones/stead".to_owned(),
                    title: Some(source.clone()),
                    found_by_root: false,
                    missing: false,
                    remote_url: None,
                },
            }))
        }
        _ => None,
    });

    let mut driver = start_wizard(&steady);
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::HarnessList { .. })
    });
    driver.key(KeyCode::Char('3'));
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::SettingsText { .. })
    });
    driver.key(KeyCode::Tab); // RootDepth
    driver.key(KeyCode::Tab); // BrowseRepos
    driver.key(KeyCode::Tab); // CloneSource
    driver.key(KeyCode::Char('e'));
    type_text(&mut driver, "soodoh/stead");
    driver.key(KeyCode::Enter);
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::ProjectCloned { .. })
    });
    assert!(steady.requests().iter().any(|req| matches!(
        &req.body,
        RequestBody::ProjectClone {
            source,
            destination: None,
            ..
        } if source == "soodoh/stead"
    )));
}

#[test]
fn step_3_settings_text_error_does_not_retry_loop() {
    let steady = FakeSteady::new();
    let text_calls = Arc::new(Mutex::new(0usize));
    let calls_ref = Arc::clone(&text_calls);
    steady.respond_with(move |body, _| match body {
        RequestBody::HarnessList => Some(Outcome::Result(ResponseBody::HarnessList {
            harnesses: harnesses(),
        })),
        RequestBody::SettingsText => {
            *calls_ref.lock().unwrap() += 1;
            Some(Outcome::Error(RequestError::new(
                ErrorCode::InvalidSettings,
                "cannot read steady.toml",
            )))
        }
        _ => None,
    });

    let mut driver = start_wizard(&steady);
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::HarnessList { .. })
    });
    driver.key(KeyCode::Char('3'));
    wait_error(&mut driver, ErrorCode::InvalidSettings);
    assert_shows(
        &driver,
        "Could not read steady.toml: cannot read steady.toml",
    );
    driver.tick();
    driver.tick_at(500);
    assert_eq!(*text_calls.lock().unwrap(), 1);

    driver.key(KeyCode::Char('r'));
    wait_error(&mut driver, ErrorCode::InvalidSettings);
    assert_eq!(*text_calls.lock().unwrap(), 2);
}

#[test]
fn step_3_rapid_root_save_waits_for_reload_and_external_removal_clears_roots() {
    let steady = FakeSteady::new();
    let text_calls = Arc::new(Mutex::new(0usize));
    let edit_calls = Arc::new(AtomicUsize::new(0));
    let text_body = Arc::new(Mutex::new(String::new()));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let rev = Arc::new(Mutex::new(1u32));

    let calls_ref = Arc::clone(&text_calls);
    let edits_ref = Arc::clone(&edit_calls);
    let body_ref = Arc::clone(&text_body);
    let release_ref = Arc::clone(&release);
    let rev_ref = Arc::clone(&rev);
    steady.respond_with(move |body, _| match body {
        RequestBody::HarnessList => Some(Outcome::Result(ResponseBody::HarnessList {
            harnesses: harnesses(),
        })),
        RequestBody::SettingsText => {
            let call = {
                let mut guard = calls_ref.lock().unwrap();
                *guard += 1;
                *guard
            };
            if call == 2 {
                let (lock, cvar) = &*release_ref;
                let ready = lock.lock().unwrap();
                let (guard, wait_result) = cvar
                    .wait_timeout_while(ready, Duration::from_secs(5), |r| !*r)
                    .unwrap();
                drop(guard);
                assert!(!wait_result.timed_out(), "reload gate timed out");
            }
            let r = *rev_ref.lock().unwrap();
            let text = body_ref.lock().unwrap().clone();
            Some(Outcome::Result(ResponseBody::SettingsText {
                revision: SettingsRevision::new(format!("r{r}")),
                text,
            }))
        }
        RequestBody::SettingsEdit { .. } => {
            edits_ref.fetch_add(1, Ordering::SeqCst);
            let mut r = rev_ref.lock().unwrap();
            *r += 1;
            Some(Outcome::Result(ResponseBody::SettingsWritten {
                revision: SettingsRevision::new(format!("r{}", *r)),
            }))
        }
        _ => None,
    });

    let mut driver = start_wizard(&steady);
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::HarnessList { .. })
    });
    driver.key(KeyCode::Char('3'));
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::SettingsText { .. })
    });
    driver.key(KeyCode::Enter);
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::SettingsWritten { .. })
    });
    assert_shows(&driver, "Saved Project root ~/Projects (depth 1)");

    // Second save before SettingsText reload returns must not overwrite with stale roots.
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Still reading steady.toml");
    assert_eq!(edit_calls.load(Ordering::SeqCst), 1);

    // Release the reload with empty steady.toml (roots removed externally) -> clears Saved roots.
    {
        let (lock, cvar) = &*release;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::SettingsText { .. })
    });
    assert_eq!(edit_calls.load(Ordering::SeqCst), 1);
    assert_shows(&driver, "Saved roots: none yet");
}

#[test]
fn step_3_relative_root_rejected_whitespace_trimmed_and_slash_guarded() {
    let steady = FakeSteady::new();
    let _settings = install_settings(&steady, "");
    steady.respond_with(|body, _| match body {
        RequestBody::HarnessList => Some(Outcome::Result(ResponseBody::HarnessList {
            harnesses: harnesses(),
        })),
        _ => None,
    });
    let scans = Arc::new(Mutex::new(Vec::<(String, u8)>::new()));
    let scans_ref = Arc::clone(&scans);
    let tui = SteadTui::on_device(HOME, ClientState::default())
        .with_home(HOME)
        .with_welcome(true)
        .with_root_scanner(move |path, depth| {
            scans_ref.lock().unwrap().push((path.to_owned(), depth));
            if path.ends_with("/Projects") || path == "~/Projects" {
                Ok(vec!["api".to_owned(), "stead".to_owned()])
            } else {
                Err(format!("cannot read `{path}`"))
            }
        });
    let mut driver = AppDriver::new(tui, steady.client());
    driver.tick();
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexSnapshot { .. }));
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::HarnessList { .. })
    });
    driver.key(KeyCode::Char('3'));
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::SettingsText { .. })
    });
    assert_shows(&driver, "Preview (2 repos): api, stead");
    scans.lock().unwrap().clear();

    // Clear `~/Projects` and enter a relative path -> rejected without saving.
    driver.key(KeyCode::Char('e'));
    for _ in 0.."~/Projects".len() {
        driver.key(KeyCode::Backspace);
    }
    type_text(&mut driver, "Projects");
    assert_shows(&driver, "must be an absolute path");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "must be an absolute path");
    assert!(
        !steady
            .requests()
            .iter()
            .any(|r| matches!(r.body, RequestBody::SettingsEdit { .. }))
    );

    // `/` is rejected before scanning and cannot be saved.
    driver.key(KeyCode::Char('e'));
    for _ in 0.."Projects".len() {
        driver.key(KeyCode::Backspace);
    }
    driver.key(KeyCode::Char('/'));
    assert_shows(&driver, "filesystem root");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "filesystem root");
    assert!(
        !steady
            .requests()
            .iter()
            .any(|r| matches!(r.body, RequestBody::SettingsEdit { .. }))
    );
    driver.tick_at(500);
    assert!(scans.lock().unwrap().is_empty());
    driver.key(KeyCode::Char('e'));

    // Debounce coalesces rapid edits and trims trailing whitespace before comparing result.
    driver.key(KeyCode::Backspace);
    type_text(&mut driver, "~/Projects ");
    assert!(scans.lock().unwrap().is_empty());
    assert_shows(&driver, "scanning…");
    driver.tick_at(800);
    assert_eq!(
        scans.lock().unwrap().as_slice(),
        &[("~/Projects".to_owned(), 1)]
    );
    assert_shows(&driver, "Preview (2 repos): api, stead");
}

#[test]
fn step_2_final_report_excludes_unmigrated_and_keeps_errors() {
    let steady = FakeSteady::new();
    steady.respond_with(|body, _| match body {
        RequestBody::HarnessList => Some(Outcome::Result(ResponseBody::HarnessList {
            harnesses: harnesses(),
        })),
        RequestBody::MigrationRun {
            harnesses, dry_run, ..
        } => {
            let name = harnesses.first().map(String::as_str).unwrap_or("claude");
            if !*dry_run && name == "agy" {
                return Some(Outcome::Error(RequestError::new(
                    ErrorCode::UnknownHarness,
                    "agy boom",
                )));
            }
            Some(Outcome::Result(ResponseBody::MigrationRan {
                dry_run: *dry_run,
                report: migration_report_for(name),
            }))
        }
        _ => None,
    });

    let mut driver = start_wizard(&steady);
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::HarnessList { .. })
    });
    driver.key(KeyCode::Char('2'));
    for _ in 0..7 {
        wait_result(&mut driver, |b| {
            matches!(b, ResponseBody::MigrationRan { dry_run: true, .. })
        });
    }
    // Uncheck `agy` and run only `claude`: Total must exclude agy's dry-run counts.
    driver.key(KeyCode::Char('j')); // pi
    driver.key(KeyCode::Char('j')); // agy
    driver.key(KeyCode::Char(' ')); // uncheck agy
    driver.key(KeyCode::Char('m'));
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::MigrationRan { dry_run: false, .. })
    });
    assert_shows(&driver, "Migration complete");
    assert_shows(&driver, "Total: 8 sessions · 5 threads · 2 projects");

    // Re-run with only `agy` selected so it fails: error banner must stay, Total must be 0,
    // and unselected `claude` from the earlier run must no longer display `done`.
    driver.key(KeyCode::Char(' ')); // check agy
    driver.key(KeyCode::Char('k')); // pi
    driver.key(KeyCode::Char('k')); // claude
    driver.key(KeyCode::Char(' ')); // uncheck claude
    driver.key(KeyCode::Char('m'));
    wait_error(&mut driver, ErrorCode::UnknownHarness);
    assert_shows(&driver, "Migration finished (1 failed)");
    assert_shows(&driver, "agy: agy boom");
    assert_shows(&driver, "Total: 0 sessions · 0 threads · 0 projects");
    assert_hides(&driver, "done ");
    assert_shows(&driver, "8s 5t 2p");

    // Moving to `agy` shows the RPC error without leaking stale dry-run counts.
    driver.key(KeyCode::Char('j')); // pi
    driver.key(KeyCode::Char('j')); // agy
    assert_shows(&driver, "error: agy boom");
    assert_hides(&driver, "agy: 3 sessions");

    // Clean re-run with only `claude` clears `agy`'s earlier `failed` state back to Ready.
    driver.key(KeyCode::Char(' ')); // uncheck agy
    driver.key(KeyCode::Char('k')); // pi
    driver.key(KeyCode::Char('k')); // claude
    driver.key(KeyCode::Char(' ')); // check claude
    driver.key(KeyCode::Char('m'));
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::MigrationRan { dry_run: false, .. })
    });
    assert_shows(&driver, "Migration complete");
    assert_shows(&driver, "done 8s 5t 2p");
    assert_hides(&driver, "failed");
}

#[test]
fn step_2_source_failed_reports_errors_partial_counts_and_dry_run_failures() {
    let steady = FakeSteady::new();
    let claude_partial = Arc::new(Mutex::new(false));
    let partial_ref = Arc::clone(&claude_partial);
    steady.respond_with(move |body, _| match body {
        RequestBody::HarnessList => Some(Outcome::Result(ResponseBody::HarnessList {
            harnesses: harnesses(),
        })),
        RequestBody::MigrationRun {
            harnesses, dry_run, ..
        } => {
            let name = harnesses.first().map(String::as_str).unwrap_or("claude");
            let report = match name {
                // Real Steady reports an unreadable home via MigrationSource.failed even on dry-run.
                "pi" => MigrationReport {
                    overlay: T3OverlayReport::NotFound,
                    sources: vec![MigrationSource {
                        harness: "pi".to_owned(),
                        home: format!("{HOME}/.pi"),
                        profile: "pi".to_owned(),
                        sessions: 0,
                        new_threads: 0,
                        new_projects: 0,
                        records_appended: 0,
                        duplicates_collapsed: 0,
                        being_written: 0,
                        empty: 0,
                        flagged: Vec::new(),
                        skipped: Vec::new(),
                        missing_content: Vec::new(),
                        failed: Some("permission denied".to_owned()),
                    }],
                },
                // Real Steady reports profile-creation failure on !dry_run via MigrationSource.failed
                // (after discovery already counted sessions).
                "agy" if !*dry_run => MigrationReport {
                    overlay: T3OverlayReport::NotFound,
                    sources: vec![MigrationSource {
                        harness: "agy".to_owned(),
                        home: format!("{HOME}/.gemini/antigravity-cli"),
                        profile: "agy".to_owned(),
                        sessions: 3,
                        new_threads: 0,
                        new_projects: 0,
                        records_appended: 0,
                        duplicates_collapsed: 0,
                        being_written: 0,
                        empty: 0,
                        flagged: Vec::new(),
                        skipped: Vec::new(),
                        missing_content: Vec::new(),
                        failed: Some(
                            "cannot add the Harness profile `agy`: steady.toml locked".to_owned(),
                        ),
                    }],
                },
                // Multi-home Harness where one home succeeds and a second home fails.
                "claude" if !*dry_run && *partial_ref.lock().unwrap() => {
                    let mut ok = migration_report_for("claude").sources.remove(0);
                    ok.home = format!("{HOME}/.claude");
                    MigrationReport {
                        overlay: T3OverlayReport::NotFound,
                        sources: vec![
                            ok,
                            MigrationSource {
                                harness: "claude".to_owned(),
                                home: format!("{HOME}/.claude-work"),
                                profile: "claude-work".to_owned(),
                                sessions: 0,
                                new_threads: 0,
                                new_projects: 0,
                                records_appended: 0,
                                duplicates_collapsed: 0,
                                being_written: 0,
                                empty: 0,
                                flagged: Vec::new(),
                                skipped: Vec::new(),
                                missing_content: Vec::new(),
                                failed: Some("work home unreadable".to_owned()),
                            },
                        ],
                    }
                }
                _ => migration_report_for(name),
            };
            Some(Outcome::Result(ResponseBody::MigrationRan {
                dry_run: *dry_run,
                report,
            }))
        }
        _ => None,
    });

    let mut driver = start_wizard(&steady);
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::HarnessList { .. })
    });
    driver.key(KeyCode::Char('2'));
    for _ in 0..7 {
        wait_result(&mut driver, |b| {
            matches!(b, ResponseBody::MigrationRan { dry_run: true, .. })
        });
    }

    // Dry-run source.failed marks `pi` as failed (not Ready 0s 0t 0p) and shows error + home.
    driver.key(KeyCode::Char('j')); // pi
    assert_shows(&driver, "error: permission denied");
    assert_shows(
        &driver,
        "homes: /home/owner/.pi (failed: permission denied)",
    );

    // Run `claude` only -> succeeds (`done 8s 5t 2p`), `pi` keeps its dry-run `failed` status.
    driver.key(KeyCode::Char('j')); // agy
    driver.key(KeyCode::Char(' ')); // uncheck agy
    driver.key(KeyCode::Char('m'));
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::MigrationRan { dry_run: false, .. })
    });
    assert_shows(&driver, "Migration complete");
    assert_shows(&driver, "done 8s 5t 2p");
    assert_shows(&driver, "failed"); // `pi` preserves its dry-run failure
    driver.key(KeyCode::Char('k')); // pi
    assert_shows(&driver, "error: permission denied");
    driver.key(KeyCode::Char('j')); // agy

    // Re-run with only `agy` selected: `agy` returns MigrationRan with source.failed = Some(...).
    // `claude` must lose `done`, `agy` must mark the run failed with error banner + homes, and
    // Total must be 0.
    driver.key(KeyCode::Char(' ')); // check agy
    driver.key(KeyCode::Char('k')); // pi
    driver.key(KeyCode::Char('k')); // claude
    driver.key(KeyCode::Char(' ')); // uncheck claude
    driver.key(KeyCode::Char('m'));
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::MigrationRan { dry_run: false, .. })
    });
    assert_shows(&driver, "Migration finished (1 failed)");
    assert_hides(&driver, "Migration complete");
    assert_shows(
        &driver,
        "agy: cannot add the Harness profile `agy`: steady.toml locked",
    );
    assert_shows(&driver, "Total: 0 sessions · 0 threads · 0 projects");
    assert_hides(&driver, "done ");

    driver.key(KeyCode::Char('j')); // pi
    driver.key(KeyCode::Char('j')); // agy
    assert_shows(
        &driver,
        "error: cannot add the Harness profile `agy`: steady.toml locked",
    );
    assert_shows(
        &driver,
        "homes: /home/owner/.gemini/antigravity-cli (failed: cannot add the Harness profile `agy`: steady.toml locked)",
    );

    // Multi-home partial failure on `claude` renders both the red error line and the healthy
    // home's counts + both homes, while resetting unchecked `agy` back to Ready.
    *claude_partial.lock().unwrap() = true;
    driver.key(KeyCode::Char(' ')); // uncheck agy
    driver.key(KeyCode::Char('k')); // pi
    driver.key(KeyCode::Char('k')); // claude
    driver.key(KeyCode::Char(' ')); // check claude
    driver.key(KeyCode::Char('m'));
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::MigrationRan { dry_run: false, .. })
    });
    assert_shows(&driver, "Migration finished (1 failed)");
    assert_shows(&driver, "Claude Code: work home unreadable");
    assert_shows(&driver, "failed 8s 5t 2p");
    assert_shows(&driver, "Total: 8 sessions · 5 threads · 2 projects");
    assert_shows(&driver, "error: work home unreadable");
    assert_shows(
        &driver,
        "Claude Code: 8 sessions · 5 threads · 2 projects · 14 appended · 2 dupes",
    );
    assert_shows(
        &driver,
        "homes: /home/owner/.claude, /home/owner/.claude-work (failed: work home unreadable)",
    );

    // Selecting both `claude` (partial failure) and `agy` (source.failed) reports 2/2 failed.
    driver.key(KeyCode::Char('j')); // pi
    driver.key(KeyCode::Char('j')); // agy
    assert_hides(&driver, "error: cannot add"); // agy reset back to Ready
    assert_shows(&driver, "agy: 3 sessions · 2 threads · 1 projects");
    driver.key(KeyCode::Char(' ')); // check agy
    driver.key(KeyCode::Char('m'));
    for _ in 0..2 {
        wait_result(&mut driver, |b| {
            matches!(b, ResponseBody::MigrationRan { dry_run: false, .. })
        });
    }
    assert_shows(&driver, "Migration finished (2 failed)");
    assert_shows(&driver, "Migration finished with 2/2 failed");
}

#[test]
fn step_2_partial_dry_run_failure_with_flagged_and_rpc_error_does_not_leak_dry_run() {
    let steady = FakeSteady::new();
    steady.respond_with(|body, _| match body {
        RequestBody::HarnessList => Some(Outcome::Result(ResponseBody::HarnessList {
            harnesses: harnesses(),
        })),
        RequestBody::MigrationRun {
            harnesses, dry_run, ..
        } => {
            let name = harnesses.first().map(String::as_str).unwrap_or("claude");
            if name == "agy" {
                if *dry_run {
                    // Multi-home dry-run partial failure with flagged conversations -> auto-selected.
                    let ok = migration_report_for("agy").sources.remove(0);
                    return Some(Outcome::Result(ResponseBody::MigrationRan {
                        dry_run: true,
                        report: MigrationReport {
                            overlay: T3OverlayReport::NotFound,
                            sources: vec![
                                ok,
                                MigrationSource {
                                    harness: "agy".to_owned(),
                                    home: format!("{HOME}/.agy-work"),
                                    profile: "agy-work".to_owned(),
                                    sessions: 0,
                                    new_threads: 0,
                                    new_projects: 0,
                                    records_appended: 0,
                                    duplicates_collapsed: 0,
                                    being_written: 0,
                                    empty: 0,
                                    flagged: Vec::new(),
                                    skipped: Vec::new(),
                                    missing_content: Vec::new(),
                                    failed: Some("dry-run work unreadable".to_owned()),
                                },
                            ],
                        },
                    }));
                }
                return Some(Outcome::Error(RequestError::new(
                    ErrorCode::UnknownHarness,
                    "real-run rpc failure",
                )));
            }
            Some(Outcome::Result(ResponseBody::MigrationRan {
                dry_run: *dry_run,
                report: migration_report_for(name),
            }))
        }
        _ => None,
    });

    let mut driver = start_wizard(&steady);
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::HarnessList { .. })
    });
    driver.key(KeyCode::Char('2'));
    for _ in 0..7 {
        wait_result(&mut driver, |b| {
            matches!(b, ResponseBody::MigrationRan { dry_run: true, .. })
        });
    }

    // Dry-run partial failure on `agy` fits error + summary + homes + flagged in 4 detail rows.
    driver.key(KeyCode::Char('j')); // pi
    driver.key(KeyCode::Char('j')); // agy
    assert_shows(&driver, "failed 3s 2t 1p");
    assert_shows(&driver, "error: dry-run work unreadable");
    assert_shows(&driver, "agy: 3 sessions · 2 threads · 1 projects");
    assert_shows(
        &driver,
        "homes: /home/owner/.gemini/antigravity-cli, /home/owner/.agy-work (failed: dry-run work unreadable)",
    );
    assert_shows(&driver, "flagged: agy-no-tx: it has no transcript");

    // Uncheck `claude` and run `agy` (auto-selected from its healthy home): real-run RPC error
    // must NOT fall back to the dry-run failure's counts or home error.
    driver.key(KeyCode::Char('k')); // pi
    driver.key(KeyCode::Char('k')); // claude
    driver.key(KeyCode::Char(' ')); // uncheck claude
    driver.key(KeyCode::Char('m'));
    wait_error(&mut driver, ErrorCode::UnknownHarness);
    driver.key(KeyCode::Char('j')); // pi
    driver.key(KeyCode::Char('j')); // agy
    assert_shows(&driver, "Migration finished (1 failed)");
    assert_shows(&driver, "agy: real-run rpc failure");
    assert_shows(&driver, "error: real-run rpc failure");
    assert_shows(&driver, "Total: 0 sessions · 0 threads · 0 projects");
    assert_hides(&driver, "failed 3s 2t 1p");
    assert_hides(&driver, "agy: 3 sessions");
    assert_hides(&driver, "dry-run work unreadable");
}

#[test]
fn welcome_prefix_and_modifier_chords_do_not_leak() {
    let steady = FakeSteady::new();
    let _settings = install_settings(&steady, "");
    steady.respond_with(|body, _| match body {
        RequestBody::HarnessList => Some(Outcome::Result(ResponseBody::HarnessList {
            harnesses: harnesses(),
        })),
        _ => None,
    });

    let mut driver = start_wizard(&steady);
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::HarnessList { .. })
    });
    driver.key(KeyCode::Char('3'));
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::SettingsText { .. })
    });
    assert_shows(&driver, "Step 3 of 3");

    // Unbound `prefix <key>` must not skip Step 3 or close the wizard.
    driver.key(control(' '));
    driver.key(KeyCode::Char('s'));
    driver.key(control(' '));
    driver.key(KeyCode::Char('b'));
    assert_shows(&driver, "Step 3 of 3");
    assert!(!driver.app().remembered().welcome_done);

    // Ctrl/Alt chords must not trigger step actions or finish the wizard.
    driver.key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
    driver.key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::ALT));
    driver.key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT));
    driver.key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    assert_shows(&driver, "Step 3 of 3");
    assert!(!driver.app().remembered().welcome_done);
}
