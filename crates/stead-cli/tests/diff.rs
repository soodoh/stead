//! The reusable diff View in the right panel and narrow sheet, against the scripted fake Steady.

mod common;

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::FakeSteady;
use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use serde_json::json;
use stead_client::ClientEvent;
use stead_protocol::Timestamp;
use stead_protocol::layout::ThreadLayout;
use stead_protocol::open_items::OpenItemsRecord;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{
    DiffRange, DiffTurnLabel, DiffTurnLabelKind, ErrorCode, Outcome, RequestBody, RequestError,
    ResponseBody,
};
use stead_protocol::terminal::{
    ForegroundProgram, TerminalId, TerminalKind, TerminalOnExit, TerminalOpenPlacement,
    TerminalRecord, TerminalSize, TerminalState,
};
use stead_protocol::thread_log::{
    CheckpointRef, Entry, EntryBody, Item, ItemId, ItemKind, Origin, ThreadId, TurnId, TurnOutcome,
};

const STEAD: &str = "/work/stead";
const THREAD_ID: &str = "t1";
const TURN_1: &str = "turn_1";
const TURN_2: &str = "turn_2";

const TURN_PATCH: &str = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,4 +1,4 @@ pub fn greet()
 pub fn greet(name: &str) -> String {
-    format!(\"hi {name}\")
+    format!(\"hello {name}\")
 }
diff --git a/Cargo.lock b/Cargo.lock
index 3333333..4444444 100644
--- a/Cargo.lock
+++ b/Cargo.lock
@@ -1,2 +1,2 @@
-version = \"0.1.0\"
+version = \"0.2.0\"
";

const THREAD_PATCH: &str = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,4 +1,5 @@ pub fn greet()
 pub fn greet(name: &str) -> String {
-    format!(\"hi {name}\")
+    let name = name.trim();
+    format!(\"hello {name}\")
 }
diff --git a/src/new.rs b/src/new.rs
new file mode 100644
--- /dev/null
+++ b/src/new.rs
@@ -0,0 +1,2 @@
+pub fn bye() {}
+// done
";

const UNCOMMITTED_PATCH: &str = "\
diff --git a/README.md b/README.md
--- a/README.md
+++ b/README.md
@@ -1,2 +1,3 @@
 # stead
+Work in progress.
";

const BRANCH_PATCH: &str = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,3 @@
 fn main() {
-    old_start();
+    new_start();
 }
";

type Driver = AppDriver<SteadTui>;

fn ts() -> Timestamp {
    "2026-12-24T11:55:00.000Z".parse().unwrap()
}

fn entry(seq: u64, turn_id: &str, id: &str, kind: ItemKind) -> Entry {
    Entry {
        seq,
        timestamp: ts(),
        turn_id: Some(TurnId::new(turn_id)),
        body: EntryBody::Create {
            item: Item {
                id: ItemId::new(id),
                turn_id: None,
                scope: None,
                session_index: 0,
                anchor: None,
                origin: Origin::Live,
                rewound_by: None,
                resolution: None,
                kind,
            },
        },
    }
}

fn a_steady_base() -> FakeSteady {
    let steady = FakeSteady::new();
    steady.upsert_index_record(
        "project",
        "stead",
        json!({ "path": STEAD, "title": "stead" }),
    );
    steady.upsert_index_record(
        "thread",
        THREAD_ID,
        json!({
            "cwd": STEAD,
            "title": "Polish greeting",
            "profile": "claude",
            "harness": "claude",
            "state": "idle",
            "project_id": "stead",
            "updated_at": "2026-12-24T11:55:00.000Z",
        }),
    );
    steady.append_thread_log(
        &ThreadId::new(THREAD_ID),
        [
            entry(
                1,
                TURN_1,
                "i1",
                ItemKind::UserMessage {
                    text: "Say hello".to_owned(),
                    attachments: Vec::new(),
                    withdrawn: false,
                    sender: None,
                },
            ),
            entry(
                2,
                TURN_1,
                "i2",
                ItemKind::AssistantMessage {
                    text: "Updated greet.".to_owned(),
                },
            ),
            entry(
                3,
                TURN_1,
                "i3",
                ItemKind::TurnDiff {
                    start_ref: CheckpointRef::new("refs/stead/cp/1/start"),
                    end_ref: CheckpointRef::new("refs/stead/cp/1/end"),
                },
            ),
            entry(
                4,
                TURN_1,
                "i4",
                ItemKind::TurnFinished {
                    outcome: TurnOutcome::Completed,
                },
            ),
            entry(
                5,
                TURN_2,
                "i5",
                ItemKind::UserMessage {
                    text: "Add bye".to_owned(),
                    attachments: Vec::new(),
                    withdrawn: false,
                    sender: None,
                },
            ),
            entry(
                6,
                TURN_2,
                "i6",
                ItemKind::TurnDiff {
                    start_ref: CheckpointRef::new("refs/stead/cp/2/start"),
                    end_ref: CheckpointRef::new("refs/stead/cp/2/end"),
                },
            ),
            entry(
                7,
                TURN_2,
                "i7",
                ItemKind::TurnFinished {
                    outcome: TurnOutcome::Completed,
                },
            ),
        ],
    );
    steady
}

fn a_steady_with_diff() -> FakeSteady {
    let steady = a_steady_base();
    steady.respond_with(|body, _| match body {
        RequestBody::ThreadDiff { range, .. } => match range {
            DiffRange::Turn { turn_id } => Some(Outcome::Result(ResponseBody::ThreadDiff {
                patch: TURN_PATCH.to_owned(),
                truncated: false,
                base_ref: None,
                labeled_turns: vec![DiffTurnLabel {
                    turn_id: turn_id.clone(),
                    kind: DiffTurnLabelKind::Pulled,
                }],
            })),
            DiffRange::Thread => Some(Outcome::Result(ResponseBody::ThreadDiff {
                patch: THREAD_PATCH.to_owned(),
                truncated: false,
                base_ref: None,
                labeled_turns: vec![
                    DiffTurnLabel {
                        turn_id: TurnId::new(TURN_1),
                        kind: DiffTurnLabelKind::Merged,
                    },
                    DiffTurnLabel {
                        turn_id: TurnId::new(TURN_2),
                        kind: DiffTurnLabelKind::PulledAndMerged,
                    },
                ],
            })),
            DiffRange::Uncommitted => Some(Outcome::Result(ResponseBody::ThreadDiff {
                patch: UNCOMMITTED_PATCH.to_owned(),
                truncated: false,
                base_ref: None,
                labeled_turns: Vec::new(),
            })),
            DiffRange::Branch { .. } => Some(Outcome::Result(ResponseBody::ThreadDiff {
                patch: BRANCH_PATCH.to_owned(),
                truncated: true,
                base_ref: Some("origin/main".to_owned()),
                labeled_turns: vec![DiffTurnLabel {
                    turn_id: TurnId::new(TURN_1),
                    kind: DiffTurnLabelKind::Pulled,
                }],
            })),
            _ => None,
        },
        _ => None,
    });
    steady
}

fn open(steady: &FakeSteady) -> Driver {
    let mut driver = AppDriver::new(SteadTui::new(STEAD), steady.client());
    driver.tick();
    driver.wait_for(|e| matches!(e, ClientEvent::EnvironmentIndexSnapshot { .. }));
    driver.wait_for(|e| matches!(e, ClientEvent::ThreadLogSnapshot { .. }));
    driver
}

fn is_diff_response(event: &ClientEvent) -> bool {
    matches!(
        event,
        ClientEvent::Response {
            outcome: Outcome::Result(ResponseBody::ThreadDiff { .. }) | Outcome::Error(_),
            ..
        }
    ) && !common::is_view_response(event)
}

#[track_caller]
fn click_text(driver: &mut Driver, needle: &str) {
    let screen = driver.screen();
    for (row_idx, line) in screen.lines().enumerate() {
        let content = line.trim_start_matches('"');
        if let Some(at) = content.find(needle) {
            let column = u16::try_from(content[..at].chars().count()).unwrap() + 1;
            driver.mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row: u16::try_from(row_idx).unwrap(),
                modifiers: KeyModifiers::NONE,
            });
            return;
        }
    }
    panic!("could not find {needle:?} in:\n{screen}");
}

#[track_caller]
fn assert_shows(driver: &Driver, needle: &str) {
    let screen = driver.screen();
    assert!(screen.contains(needle), "expected {needle:?} in:\n{screen}");
}

#[track_caller]
fn assert_hides(driver: &Driver, needle: &str) {
    let screen = driver.screen();
    assert!(
        !screen.contains(needle),
        "did not expect {needle:?} in:\n{screen}"
    );
}

fn diff_requests(steady: &FakeSteady) -> Vec<(DiffRange, bool)> {
    steady
        .requests()
        .into_iter()
        .filter_map(|req| match req.body {
            RequestBody::ThreadDiff {
                range,
                ignore_whitespace,
                ..
            } => Some((range, ignore_whitespace)),
            _ => None,
        })
        .collect()
}

#[test]
fn all_four_ranges_render_with_labels_and_snapshots() {
    let steady = a_steady_with_diff();
    let mut driver = open(&steady);
    driver.save_config("[conversation]\nfinished = \"open\"\n");

    // Clicking the Turn 1 link in the conversation opens that exact Turn's diff (PR #578).
    click_text(&mut driver, "Changes of this Turn");
    driver.wait_for(is_diff_response);
    assert_eq!(
        diff_requests(&steady),
        vec![(
            DiffRange::Turn {
                turn_id: TurnId::new(TURN_1),
            },
            false,
        )]
    );
    assert_shows(&driver, "Turn turn_1: pulled");
    assert_shows(&driver, "Cargo.lock");
    assert_shows(&driver, "(collapsed)");
    assert_hides(&driver, "version = \"0.1.0\"");
    assert_app_snapshots!(driver, "range_turn_unified");

    // Next tab: whole Thread, with merged + pulled & merged labels.
    driver.key(KeyCode::Tab);
    driver.wait_for(is_diff_response);
    assert_shows(&driver, "Turn turn_1: merged");
    assert_shows(&driver, "pulled & merged");
    assert_shows(&driver, "src/new.rs");
    assert_app_snapshots!(driver, "range_thread");

    // Next tab: Uncommitted.
    driver.key(KeyCode::Tab);
    driver.wait_for(is_diff_response);
    assert_shows(&driver, "README.md");
    assert_shows(&driver, "Work in progress.");
    assert_app_snapshots!(driver, "range_uncommitted");

    // Next tab: Branch against base (with truncated notice and pulled label).
    driver.key(KeyCode::Tab);
    driver.wait_for(is_diff_response);
    assert_shows(&driver, "vs origin/main");
    assert_shows(&driver, "Turn turn_1: pulled");
    assert_shows(&driver, "truncated");
    assert_shows(&driver, "new_start();");
    assert_app_snapshots!(driver, "range_branch");

    assert_eq!(
        diff_requests(&steady),
        vec![
            (
                DiffRange::Turn {
                    turn_id: TurnId::new(TURN_1),
                },
                false,
            ),
            (DiffRange::Thread, false),
            (DiffRange::Uncommitted, false),
            (DiffRange::Branch { base: None }, false),
        ]
    );
}

#[test]
fn split_layout_and_collapsed_files_respect_config_and_toggle() {
    let steady = a_steady_with_diff();
    let mut driver = open(&steady);
    driver.save_config("[diff]\nlayout = \"split\"\n");
    click_text(&mut driver, " diff ");
    driver.wait_for(is_diff_response);

    // Header toggle opens the latest Turn (turn_2).
    assert_eq!(
        diff_requests(&steady),
        vec![(
            DiffRange::Turn {
                turn_id: TurnId::new(TURN_2),
            },
            false,
        )]
    );
    assert_shows(&driver, "│");
    assert_shows(&driver, "(collapsed)");
    assert_app_snapshots!(driver, "split_collapsed");

    // Navigate to Cargo.lock and expand it with `z`.
    driver.key(KeyCode::Char('j'));
    driver.key(KeyCode::Char('z'));
    assert_hides(&driver, "(collapsed)");
    assert_shows(&driver, "version = \"0.1");
    assert_shows(&driver, "version = \"0.2");
    assert_app_snapshots!(driver, "expanded_lock");

    // Changing diff.collapse re-applies defaults live; ignore_whitespace refetches.
    driver.save_config(
        "[diff]\nlayout = \"split\"\nignore_whitespace = true\ncollapse = [\"src/*.rs\"]\n",
    );
    driver.wait_for(is_diff_response);
    assert!(
        driver.screen().contains("(collapsed)"),
        "src/lib.rs should collapse after config reload:\n{}",
        driver.screen()
    );
    assert_eq!(
        diff_requests(&steady).last(),
        Some(&(
            DiffRange::Turn {
                turn_id: TurnId::new(TURN_2),
            },
            true,
        ))
    );
}

#[test]
fn pressing_p_opens_patch_in_pager_one_shot_tab() {
    let steady = a_steady_with_diff();
    let mut driver = open(&steady);
    click_text(&mut driver, " diff ");
    driver.wait_for(is_diff_response);

    steady.respond_with(|body, _| match body {
        RequestBody::TerminalOpen(open) => {
            assert_eq!(open.on_exit, TerminalOnExit::Close);
            assert!(matches!(
                open.placement,
                Some(TerminalOpenPlacement::NewTab { .. })
            ));
            let cmd = open.command.as_deref().expect("pager command");
            assert!(cmd.contains("${PAGER:-less -R}"), "{cmd}");
            assert!(cmd.contains("{file}"), "{cmd}");
            let input = open.input_file.as_ref().expect("input_file");
            assert_eq!(input.name, "diff.patch");
            assert_eq!(input.bytes, TURN_PATCH.as_bytes());
            Some(Outcome::Result(ResponseBody::TerminalOpened {
                terminal_id: TerminalId::new("term_pager"),
            }))
        }
        _ => None,
    });

    let pager_id = TerminalId::new("term_pager");
    steady.seed_terminal(
        &pager_id,
        TerminalSize::new(80, 24).unwrap(),
        "diff --git a/src/lib.rs b/src/lib.rs\r\n-format!(\"hi {name}\")\r\n+format!(\"hello {name}\")\r\n(END)",
    );
    steady.upsert_index_record(
        "terminal",
        pager_id.as_str(),
        serde_json::to_value(TerminalRecord {
            id: pager_id.clone(),
            project_id: Some(ProjectId::new("stead")),
            thread_id: Some(ThreadId::new(THREAD_ID)),
            kind: TerminalKind::Shell,
            ephemeral: false,
            on_exit: TerminalOnExit::Close,
            title: None,
            cwd: STEAD.to_owned(),
            foreground_program: Some(ForegroundProgram {
                name: "less".to_owned(),
                is_shell: false,
            }),
            size: TerminalSize::new(80, 24).unwrap(),
            state: TerminalState::Running,
            attachable: true,
            bell_count: 0,
            output_count: 0,
        })
        .unwrap(),
    );
    let mut open_items = OpenItemsRecord::empty(ProjectId::new("stead"));
    let layout: ThreadLayout = serde_json::from_value(json!({
        "version": 1,
        "revision": 1,
        "conversation_pane": null,
        "tabs": [{
            "id": "tab_pager",
            "kind": "terminal",
            "name": null,
            "root": { "pane": pager_id.as_str() },
        }],
    }))
    .unwrap();
    open_items.layouts.insert(ThreadId::new(THREAD_ID), layout);
    steady.upsert_index_record(
        "open_items",
        "stead",
        serde_json::to_value(open_items).unwrap(),
    );

    driver.key(KeyCode::Char('P'));
    driver.wait_for(|e| {
        matches!(
            e,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::TerminalOpened { .. }),
                ..
            }
        )
    });
    driver.wait_for(|e| matches!(e, ClientEvent::TerminalAttached { .. }));
    assert_app_snapshots!(driver, "pager_launched");
}

#[test]
fn f1_help_shows_diff_context_and_esc_closes_panel() {
    let steady = a_steady_with_diff();
    let mut driver = open(&steady);
    click_text(&mut driver, " diff ");
    driver.wait_for(is_diff_response);

    driver.key(KeyCode::F(1));
    assert_shows(&driver, " diff");
    assert_shows(&driver, "Open the diff in $PAGER");
    assert_shows(&driver, "Close");
    assert_hides(&driver, "page.settings");

    // Close help, then close panel with Esc (bound in Context::Diff).
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    assert_hides(&driver, "Esc closes");
    assert_shows(&driver, "connected · idle");

    // Error state displays cleanly and P with no patch refuses politely.
    let err_steady = a_steady_base();
    err_steady.respond_with(|body, _| match body {
        RequestBody::ThreadDiff { .. } => Some(Outcome::Error(RequestError {
            code: ErrorCode::NotAGitRepository,
            message: "the Thread's directory isn't inside a git repository".to_owned(),
            details: None,
        })),
        _ => None,
    });
    let mut err_driver = open(&err_steady);
    click_text(&mut err_driver, " diff ");
    err_driver.wait_for(is_diff_response);
    assert_shows(&err_driver, "isn't inside");
    assert_shows(&err_driver, "a git repository");
    err_driver.key(KeyCode::Char('P'));
    assert_shows(&err_driver, "There is no patch to open");
    let opens = err_steady
        .requests()
        .into_iter()
        .filter(|r| matches!(r.body, RequestBody::TerminalOpen(_)))
        .count();
    assert_eq!(opens, 0);

    // Clicking Turn 1, closing with Esc, and reopening via header toggle requests latest Turn (turn_2).
    let turn_steady = a_steady_with_diff();
    let mut turn_driver = open(&turn_steady);
    turn_driver.save_config("[conversation]\nfinished = \"open\"\n");
    click_text(&mut turn_driver, "Changes of this Turn");
    turn_driver.wait_for(is_diff_response);
    turn_driver.key(KeyCode::Esc);
    click_text(&mut turn_driver, " diff ");
    turn_driver.wait_for(is_diff_response);
    assert_eq!(
        diff_requests(&turn_steady),
        vec![
            (
                DiffRange::Turn {
                    turn_id: TurnId::new(TURN_1),
                },
                false,
            ),
            (
                DiffRange::Turn {
                    turn_id: TurnId::new(TURN_2),
                },
                false,
            ),
        ]
    );
}

#[test]
fn switching_threads_preserves_diff_tab_and_waits_for_log_on_turn() {
    let steady = a_steady_with_diff();
    steady.upsert_index_record(
        "thread",
        "t2",
        json!({
            "cwd": STEAD,
            "title": "Second thread",
            "profile": "claude",
            "harness": "claude",
            "state": "idle",
            "project_id": "stead",
            "updated_at": "2026-12-24T11:50:00.000Z",
        }),
    );
    steady.append_thread_log(
        &ThreadId::new("t2"),
        [entry(
            1,
            "t2_turn",
            "j1",
            ItemKind::TurnDiff {
                start_ref: CheckpointRef::new("refs/stead/cp/t2/start"),
                end_ref: CheckpointRef::new("refs/stead/cp/t2/end"),
            },
        )],
    );
    steady.upsert_index_record(
        "thread",
        "t3",
        json!({
            "cwd": STEAD,
            "title": "Empty thread",
            "profile": "claude",
            "harness": "claude",
            "state": "idle",
            "project_id": "stead",
            "updated_at": "2026-12-24T11:40:00.000Z",
        }),
    );
    steady.append_thread_log(&ThreadId::new("t3"), []);

    let mut driver = open(&steady);
    click_text(&mut driver, " diff ");
    driver.wait_for(is_diff_response);

    // Switch to Branch, then switch to t2: Branch stays active.
    driver.key(KeyCode::Char('H'));
    driver.wait_for(is_diff_response);
    click_text(&mut driver, "Second thread");
    driver.wait_for(|e| {
        matches!(
            e,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ThreadDiff {
                    base_ref: Some(_),
                    ..
                }),
                ..
            }
        )
    });
    assert_shows(&driver, "vs origin/main");

    // Switch to Turn on t2 (clicking the panel focuses it), then switch back to t1: waits for log
    // and requests t1's latest Turn.
    click_text(&mut driver, " Turn ");
    driver.wait_for(is_diff_response);
    click_text(&mut driver, "Polish greeting");
    driver.wait_for(|e| matches!(e, ClientEvent::ThreadLogSnapshot { .. }));
    driver.wait_for(is_diff_response);
    assert_shows(&driver, "Turn turn_2: pulled");

    // Switch to empty thread t3 while on Turn: falls back to Uncommitted after its log loads.
    click_text(&mut driver, "Empty thread");
    driver.wait_for(|e| matches!(e, ClientEvent::ThreadLogSnapshot { .. }));
    driver.wait_for(is_diff_response);
    assert_shows(&driver, "README.md");

    let by_thread: Vec<(String, DiffRange)> = steady
        .requests()
        .into_iter()
        .filter_map(|req| match req.body {
            RequestBody::ThreadDiff {
                thread_id, range, ..
            } => Some((thread_id.as_str().to_owned(), range)),
            _ => None,
        })
        .collect();
    assert_eq!(
        by_thread,
        vec![
            (
                THREAD_ID.to_owned(),
                DiffRange::Turn {
                    turn_id: TurnId::new(TURN_2),
                },
            ),
            (THREAD_ID.to_owned(), DiffRange::Branch { base: None }),
            ("t2".to_owned(), DiffRange::Branch { base: None }),
            (
                "t2".to_owned(),
                DiffRange::Turn {
                    turn_id: TurnId::new("t2_turn"),
                },
            ),
            (
                THREAD_ID.to_owned(),
                DiffRange::Turn {
                    turn_id: TurnId::new(TURN_2),
                },
            ),
            ("t3".to_owned(), DiffRange::Uncommitted),
        ]
    );
}

#[test]
fn diff_panel_ignores_stale_responses() {
    let steady = a_steady_with_diff();
    let mut driver = open(&steady);
    click_text(&mut driver, " diff ");
    // Immediately switch to Branch before draining earlier responses.
    driver.key(KeyCode::Char('L'));
    driver.key(KeyCode::Char('L'));
    driver.key(KeyCode::Char('L'));
    driver.wait_for(|e| {
        matches!(
            e,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ThreadDiff {
                    base_ref: Some(_),
                    ..
                }),
                ..
            }
        )
    });
    assert_shows(&driver, "vs origin/main");
    assert_hides(&driver, "Cargo.lock");
}
