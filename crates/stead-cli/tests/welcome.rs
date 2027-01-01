//! Seam 1 tests of the welcome wizard against a scripted fake Steady: `insta` snapshots at
//! 120×40, 80×24, and 60×20 covering all three steps, plus sign-in Terminal open and re-read,
//! per-Harness Migration progress, Project root preview/save, directory picker, clone, skip,
//! back, re-run, and `welcome_done` persistence.

mod common;

use std::sync::{Arc, Mutex};

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::FakeSteady;
use common::open_thread::{assert_hides, assert_shows, control, type_text};
use ratatui::crossterm::event::KeyCode;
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

fn migration_report_for(harness: &str, dry_run: bool) -> MigrationReport {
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
            records_appended: if dry_run { 14 } else { 14 },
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
                report: migration_report_for(name, *dry_run),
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
                report: migration_report_for(name, *dry_run),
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

    // Clone a repository via `owner/repo`.
    driver.key(KeyCode::Tab); // CloneSource
    driver.key(KeyCode::Char('e'));
    type_text(&mut driver, "soodoh/stead");
    driver.key(KeyCode::Enter);
    wait_result(&mut driver, |b| {
        matches!(b, ResponseBody::ProjectCloned { .. })
    });
    assert_shows(&driver, "Cloned Project soodoh/stead");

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
