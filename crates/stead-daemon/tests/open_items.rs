//! Seam 1 integration tests for Open items: real in-process `stead-daemon` + real `steady hold`
//! PTY holders driven through `stead-client`, verifying Open items persistence, cross-client
//! Environment index sync, `stead-protocol` layout validation and CAS revision conflict
//! rejection, Steady layout-mutation hooks (placement, close, `on_exit = "close"`, Worktree
//! setup Tab), ended `on_exit = "keep"` preservation, and View-close preservation.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use common::{Home, PATIENCE, next_event, outcome, wait_for};
use serde_json::json;
use stead_client::{Client, ClientEvent};
use stead_daemon::database::open_items::{self, OpenItemsError, TerminalPlacement};
use stead_daemon::database::terminals::TerminalCommand;
use stead_daemon::database::{Database, MIGRATIONS, environment_index, threads as db_threads};
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_daemon::terminals::{SpawnTerminal, SpawnWorktreeSetup};
use stead_protocol::Timestamp;
use stead_protocol::environment_index::{IndexChange, MAX_RECORD_LEN};
use stead_protocol::layout::{
    ClientEditRefusal, LayoutNode, LayoutOp, LayoutViolation, MoveDirection, Reapplied,
    SplitDirection, TabId, TabKind, TabPosition, ThreadLayout,
};
use stead_protocol::open_items::{MAX_LAYOUT_REVISION, OPEN_ITEMS_RECORD_KIND, OpenItemsRecord};
use stead_protocol::project::ProjectId;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, ResponseBody, ViewedObject};
use stead_protocol::stream::SubscriptionId;
use stead_protocol::terminal::{
    NewTabPosition, TERMINAL_RECORD_KIND, TerminalEndReason, TerminalId, TerminalKind,
    TerminalOnExit, TerminalOpen, TerminalOpenPlacement, TerminalRecord, TerminalSize,
    TerminalState,
};
use stead_protocol::thread_log::ThreadId;

fn steady_options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let status = Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success(), "git init failed");
}

fn request_ok(client: &Client, body: RequestBody) -> ResponseBody {
    let id = client.request(body);
    match outcome(client, id) {
        Outcome::Result(result) => result,
        Outcome::Error(error) => panic!("unexpected request error: {error:?}"),
    }
}

fn add_project(client: &Client, repo: &Path) -> ProjectId {
    match request_ok(
        client,
        RequestBody::ProjectAdd {
            path: repo.to_string_lossy().into_owned(),
            title: None,
        },
    ) {
        ResponseBody::ProjectAdded { project } => project.id,
        other => panic!("expected ProjectAdded, got {other:?}"),
    }
}

fn create_thread(client: &Client, cwd: &Path, title: &str) -> ThreadId {
    match request_ok(
        client,
        RequestBody::ThreadCreate {
            cwd: cwd.to_string_lossy().into_owned(),
            title: Some(title.to_owned()),
            options: None,
            workspace: None,
        },
    ) {
        ResponseBody::ThreadCreated { thread } => thread.id,
        other => panic!("expected ThreadCreated, got {other:?}"),
    }
}

fn subscribe_index(client: &Client) -> SubscriptionId {
    let sub = client.subscribe_environment_index();
    loop {
        if let ClientEvent::EnvironmentIndexSnapshot {
            subscription_id, ..
        } = next_event(client)
            && subscription_id == sub
        {
            return sub;
        }
    }
}

fn open_items_from_index(
    client: &Client,
    index_sub: SubscriptionId,
    project_id: &ProjectId,
) -> Option<OpenItemsRecord> {
    let (_, records) = client.environment_index(index_sub)?;
    let value = records.get(OPEN_ITEMS_RECORD_KIND, project_id.as_str())?;
    Some(serde_json::from_value(value.clone()).expect("valid OpenItemsRecord JSON"))
}

fn wait_for_open_items(
    client: &Client,
    index_sub: SubscriptionId,
    project_id: &ProjectId,
    what: &str,
    mut predicate: impl FnMut(&OpenItemsRecord) -> bool,
) -> OpenItemsRecord {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(record) = open_items_from_index(client, index_sub, project_id)
            && predicate(&record)
        {
            return record;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(
            !left.is_zero(),
            "timed out waiting for {what}; latest={:?}",
            open_items_from_index(client, index_sub, project_id)
        );
        let _ = client
            .events()
            .recv_timeout(left.min(Duration::from_millis(50)));
    }
}

fn wait_for_open_items_absent(
    client: &Client,
    index_sub: SubscriptionId,
    project_id: &ProjectId,
    what: &str,
) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if open_items_from_index(client, index_sub, project_id).is_none() {
            return;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "timed out waiting for {what}");
        let _ = client
            .events()
            .recv_timeout(left.min(Duration::from_millis(50)));
    }
}

#[test]
fn open_items_persist_sync_across_clients_and_clean_up_on_project_delete() {
    let home = Home::new();
    let repo_a = home.paths().data.join("repo-a");
    let repo_b = home.paths().data.join("repo-b");
    init_git_repo(&repo_a);
    init_git_repo(&repo_b);

    let steady = home.start(steady_options(&home));
    let (client_a, _) = home.connect();
    let (client_b, _) = home.connect();
    let sub_a = subscribe_index(&client_a);
    let sub_b = subscribe_index(&client_b);

    // Pre-existing Thread created before ProjectAdd gets linked and added to Open items.
    let pre_thread = create_thread(&client_a, &repo_a, "before project add");
    let project_a = add_project(&client_a, &repo_a);

    for (client, sub) in [(&client_a, sub_a), (&client_b, sub_b)] {
        let record = wait_for_open_items(
            client,
            sub,
            &project_a,
            "linked thread in open_items",
            |r| r.threads == [pre_thread.clone()],
        );
        assert_eq!(record.project_id, project_a);
        assert!(record.terminals.is_empty());
        assert_eq!(
            record.layouts,
            BTreeMap::from([(pre_thread.clone(), ThreadLayout::new())])
        );
    }

    // Creating a second Thread updates Open items live on both clients in order.
    let thread_2 = create_thread(&client_b, &repo_a, "second thread");
    let expected_threads = vec![pre_thread.clone(), thread_2.clone()];
    let expected_layouts = BTreeMap::from([
        (pre_thread.clone(), ThreadLayout::new()),
        (thread_2.clone(), ThreadLayout::new()),
    ]);
    for (client, sub) in [(&client_a, sub_a), (&client_b, sub_b)] {
        let record = wait_for_open_items(client, sub, &project_a, "second thread synced", |r| {
            r.threads == expected_threads
        });
        assert_eq!(record.layouts, expected_layouts);
    }

    // A second Project gets its own independent empty Open items record.
    let project_b = add_project(&client_a, &repo_b);
    let empty_b = wait_for_open_items(
        &client_b,
        sub_b,
        &project_b,
        "empty project B open_items",
        |_| true,
    );
    assert_eq!(empty_b, OpenItemsRecord::empty(project_b.clone()));

    // Restart Steady: persisted Open items survive and appear in fresh Environment index snapshots.
    drop(client_a);
    drop(client_b);
    drop(steady);

    let _steady = home.start(steady_options(&home));
    let (reconnected, _) = home.connect();
    let sub = subscribe_index(&reconnected);
    let persisted_a = open_items_from_index(&reconnected, sub, &project_a)
        .expect("project A open_items persisted across restart");
    assert_eq!(persisted_a.threads, expected_threads);
    assert_eq!(persisted_a.layouts, expected_layouts);
    assert_eq!(
        open_items_from_index(&reconnected, sub, &project_b),
        Some(OpenItemsRecord::empty(project_b.clone()))
    );

    // Deleting Project A removes its Open items record while leaving Project B untouched.
    request_ok(
        &reconnected,
        RequestBody::ProjectDelete {
            project_id: project_a.clone(),
            confirm: true,
        },
    );
    wait_for_open_items_absent(
        &reconnected,
        sub,
        &project_a,
        "project A open_items deleted",
    );
    assert_eq!(
        open_items_from_index(&reconnected, sub, &project_b),
        Some(OpenItemsRecord::empty(project_b))
    );
}

fn spawn_sleeping_terminal(
    steady: &stead_daemon::serve::RunningSteady,
    project_id: Option<ProjectId>,
    thread_id: Option<ThreadId>,
    cwd: &Path,
    ephemeral: bool,
) -> TerminalId {
    steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id,
            thread_id,
            cwd: cwd.to_path_buf(),
            kind: TerminalKind::Command,
            command: TerminalCommand::Exec {
                program: PathBuf::from("/bin/sh"),
                args: vec!["-c".to_owned(), "sleep 60".to_owned()],
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ephemeral,
            on_exit: TerminalOnExit::Keep,
            size: None,
            placement: None,
            on_ended: None,
        })
        .unwrap()
        .id
}

fn ts(millis: i64) -> Timestamp {
    Timestamp::from_unix_millis(millis).unwrap()
}

#[test]
fn layout_edits_enforce_cas_validation_unknown_tabs_and_record_size_limit() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client_a, _) = home.connect();
    let (client_b, _) = home.connect();
    let sub_a = subscribe_index(&client_a);
    let sub_b = subscribe_index(&client_b);

    let project_id = add_project(&client_a, &repo);
    let thread_a = create_thread(&client_a, &repo, "thread A");
    let thread_b = create_thread(&client_a, &repo, "thread B");

    let trm_a1 = spawn_sleeping_terminal(
        &steady,
        Some(project_id.clone()),
        Some(thread_a.clone()),
        &repo,
        false,
    );
    let trm_a2 = spawn_sleeping_terminal(
        &steady,
        Some(project_id.clone()),
        Some(thread_a.clone()),
        &repo,
        false,
    );
    let trm_b1 = spawn_sleeping_terminal(
        &steady,
        Some(project_id.clone()),
        Some(thread_b.clone()),
        &repo,
        false,
    );
    let trm_proj = spawn_sleeping_terminal(&steady, Some(project_id.clone()), None, &repo, false);
    let trm_ephemeral = spawn_sleeping_terminal(
        &steady,
        Some(project_id.clone()),
        Some(thread_a.clone()),
        &repo,
        true,
    );

    // Ephemeral Terminal must not appear in Open items; non-ephemeral ones must.
    let initial = wait_for_open_items(
        &client_a,
        sub_a,
        &project_id,
        "non-ephemeral terminals in open_items",
        |r| {
            r.terminals
                == [
                    trm_a1.clone(),
                    trm_a2.clone(),
                    trm_b1.clone(),
                    trm_proj.clone(),
                ]
        },
    );
    assert!(!initial.terminals.contains(&trm_ephemeral));

    // 1. Valid client layout edit via pure LayoutOp bumps revision from 0 -> 1 and syncs to both clients.
    let base = initial.layouts[&thread_a].clone();
    assert_eq!(base.revision, 0);
    let tab_1 = TabId::new("tab_01");
    let edit_1 = LayoutOp::OpenTab {
        tab: tab_1.clone(),
        terminal: trm_a1.clone(),
        position: TabPosition::End,
    }
    .apply(&base)
    .unwrap();
    let stored_1 = steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_a = thread_a.clone();
            let edit_1 = edit_1.clone();
            move |tx| {
                open_items::edit_layout(
                    tx,
                    &project_id,
                    &thread_a,
                    0,
                    edit_1,
                    ts(1_700_000_001_000),
                )
            }
        })
        .unwrap()
        .unwrap();
    assert_eq!(stored_1.revision, 1);
    assert_eq!(stored_1.terminals(), vec![&trm_a1]);

    for (client, sub) in [(&client_a, sub_a), (&client_b, sub_b)] {
        let synced = wait_for_open_items(client, sub, &project_id, "rev 1 synced", |r| {
            r.layouts.get(&thread_a).is_some_and(|l| l.revision == 1)
        });
        assert_eq!(synced.layouts[&thread_a], stored_1);
    }

    // 2. CAS revision conflict: stale base_revision (0) is rejected with the latest document (rev 1),
    // and client re-applies its LayoutOp onto `latest` to commit rev 2.
    let concurrent_op = LayoutOp::SetConversationPane {
        terminal: trm_a2.clone(),
    };
    let stale_doc = concurrent_op.apply(&base).unwrap();
    let conflict = steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_a = thread_a.clone();
            move |tx| {
                open_items::edit_layout(
                    tx,
                    &project_id,
                    &thread_a,
                    0,
                    stale_doc,
                    ts(1_700_000_002_000),
                )
            }
        })
        .unwrap()
        .unwrap_err();
    let OpenItemsError::RevisionConflict { latest } = conflict else {
        panic!("expected RevisionConflict, got {conflict:?}");
    };
    assert_eq!(*latest, stored_1);

    let Reapplied::Changed(rebased) = concurrent_op.reapply(&latest) else {
        panic!("expected Changed on reapply");
    };
    let stored_2 = steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_a = thread_a.clone();
            move |tx| {
                open_items::edit_layout(
                    tx,
                    &project_id,
                    &thread_a,
                    latest.revision,
                    rebased,
                    ts(1_700_000_003_000),
                )
            }
        })
        .unwrap()
        .unwrap();
    assert_eq!(stored_2.revision, 2);
    assert_eq!(stored_2.terminals(), vec![&trm_a2, &trm_a1]);

    // 3. Validation rejects Terminals from another Thread, Project-level Terminals, ephemeral
    // Terminals, and unknown Terminals.
    for forbidden in [
        trm_b1.clone(),
        trm_proj.clone(),
        trm_ephemeral.clone(),
        TerminalId::new("trm_nonexistent"),
    ] {
        let bad_op = LayoutOp::SplitPane {
            pane: trm_a1.clone(),
            direction: SplitDirection::Beside,
            terminal: forbidden.clone(),
        };
        let bad_doc = bad_op.apply(&stored_2).unwrap();
        let err = steady
            .database()
            .write({
                let project_id = project_id.clone();
                let thread_a = thread_a.clone();
                move |tx| {
                    open_items::edit_layout(
                        tx,
                        &project_id,
                        &thread_a,
                        2,
                        bad_doc,
                        ts(1_700_000_004_000),
                    )
                }
            })
            .unwrap()
            .unwrap_err();
        assert_eq!(
            err,
            OpenItemsError::InvalidLayout(LayoutViolation::TerminalNotAllowed(forbidden.clone()))
        );

        let op_err = steady
            .database()
            .write({
                let project_id = project_id.clone();
                let thread_a = thread_a.clone();
                move |tx| {
                    open_items::apply_op(
                        tx,
                        &project_id,
                        &thread_a,
                        Some(2),
                        &bad_op,
                        ts(1_700_000_004_000),
                    )
                }
            })
            .unwrap()
            .unwrap_err();
        assert_eq!(
            op_err,
            OpenItemsError::InvalidLayout(LayoutViolation::TerminalNotAllowed(forbidden))
        );
    }

    // 4. Safe revision bound (< 2^53) is enforced.
    let overflow_rev = MAX_LAYOUT_REVISION + 1;
    let err = steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_a = thread_a.clone();
            let doc = stored_2.clone();
            move |tx| {
                open_items::edit_layout(
                    tx,
                    &project_id,
                    &thread_a,
                    overflow_rev,
                    doc,
                    ts(1_700_000_005_000),
                )
            }
        })
        .unwrap()
        .unwrap_err();
    assert_eq!(err, OpenItemsError::InvalidRevision(overflow_rev));

    // 5. Unknown Tab kinds: client edit cannot add/remove/change one, but can move one;
    // Steady's own `apply_op` keeps unknown Tabs untouched.
    let browser_tab_id = TabId::new("tab_browser");
    let with_browser_json = json!({
        "version": 1,
        "revision": 2,
        "conversation_pane": { "terminal": trm_a2.as_str(), "visible": true },
        "tabs": [
            { "id": tab_1.as_str(), "kind": "terminal", "name": null, "root": { "pane": trm_a1.as_str() } },
            { "id": browser_tab_id.as_str(), "kind": "browser", "url": "https://example.com" }
        ]
    });
    let with_browser: ThreadLayout = serde_json::from_value(with_browser_json).unwrap();
    let add_err = steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_a = thread_a.clone();
            let doc = with_browser.clone();
            move |tx| {
                open_items::edit_layout(tx, &project_id, &thread_a, 2, doc, ts(1_700_000_006_000))
            }
        })
        .unwrap()
        .unwrap_err();
    assert_eq!(
        add_err,
        OpenItemsError::ClientEditRefused(ClientEditRefusal::TabAdded(browser_tab_id.clone()))
    );

    // Seed an unknown Tab (as a future build would store it) and verify move works, modify/remove fail.
    steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_a = thread_a.clone();
            let doc_json = serde_json::to_string(&with_browser).unwrap();
            move |tx| {
                tx.execute(
                    "UPDATE open_item_threads SET layout = ?3, revision = 2 WHERE project_id = ?1 AND thread_id = ?2",
                    [project_id.as_str(), thread_a.as_str(), &doc_json],
                )?;
                Ok(())
            }
        })
        .unwrap();

    // Moving the unknown Tab left is allowed.
    let moved_doc = LayoutOp::MoveTab {
        tab: browser_tab_id.clone(),
        direction: MoveDirection::Left,
    }
    .apply(&with_browser)
    .unwrap();
    let stored_3 = steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_a = thread_a.clone();
            move |tx| {
                open_items::edit_layout(
                    tx,
                    &project_id,
                    &thread_a,
                    2,
                    moved_doc,
                    ts(1_700_000_007_000),
                )
            }
        })
        .unwrap()
        .unwrap();
    assert_eq!(stored_3.revision, 3);
    assert_eq!(stored_3.tabs[0].id, browser_tab_id);
    assert_eq!(stored_3.tabs[1].id, tab_1);

    // Removing the unknown Tab via client edit is refused.
    let mut removed_browser = stored_3.clone();
    removed_browser.tabs.remove(0);
    let remove_err = steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_a = thread_a.clone();
            move |tx| {
                open_items::edit_layout(
                    tx,
                    &project_id,
                    &thread_a,
                    3,
                    removed_browser,
                    ts(1_700_000_008_000),
                )
            }
        })
        .unwrap()
        .unwrap_err();
    assert_eq!(
        remove_err,
        OpenItemsError::ClientEditRefused(ClientEditRefusal::TabRemoved(browser_tab_id.clone()))
    );

    // Steady's own `apply_op` (e.g. hiding conversation pane) keeps the unknown Tab in place.
    let stored_4 = steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_a = thread_a.clone();
            move |tx| {
                open_items::apply_op(
                    tx,
                    &project_id,
                    &thread_a,
                    Some(3),
                    &LayoutOp::ShowConversationPane { visible: false },
                    ts(1_700_000_009_000),
                )
            }
        })
        .unwrap()
        .unwrap();
    assert_eq!(stored_4.revision, 4);
    assert_eq!(stored_4.tabs[0].id, browser_tab_id);
    assert!(!stored_4.conversation_pane.as_ref().unwrap().visible);

    // 6. Oversized edit exceeding MAX_RECORD_LEN is refused cleanly WITHOUT diverging SQLite
    // from the Environment index or dropping connections.
    let mut oversized = stored_4.clone();
    oversized
        .extra
        .insert("padding".to_owned(), json!("x".repeat(MAX_RECORD_LEN)));
    let size_err = steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_a = thread_a.clone();
            move |tx| {
                open_items::edit_layout(
                    tx,
                    &project_id,
                    &thread_a,
                    4,
                    oversized,
                    ts(1_700_000_010_000),
                )
            }
        })
        .unwrap()
        .unwrap_err();
    assert_eq!(size_err, OpenItemsError::RecordTooLarge);

    // Verify stored DB layout AND client index record are still both at revision 4.
    let db_after = steady
        .database()
        .read(|conn| open_items::thread_layout(conn, &project_id, &thread_a))
        .unwrap()
        .unwrap();
    assert_eq!(db_after, stored_4);
    let synced_after =
        wait_for_open_items(&client_b, sub_b, &project_id, "rev 4 still synced", |r| {
            r.layouts.get(&thread_a).is_some_and(|l| l.revision == 4)
        });
    assert_eq!(synced_after.layouts[&thread_a], stored_4);

    // A normal edit right after still works and reaches clients over the same connection.
    let stored_5 = steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_a = thread_a.clone();
            move |tx| {
                open_items::apply_op(
                    tx,
                    &project_id,
                    &thread_a,
                    Some(4),
                    &LayoutOp::RenameTab {
                        tab: tab_1.clone(),
                        name: Some("shell".to_owned()),
                    },
                    ts(1_700_000_011_000),
                )
            }
        })
        .unwrap()
        .unwrap();
    assert_eq!(stored_5.revision, 5);
    let synced_5 = wait_for_open_items(
        &client_b,
        sub_b,
        &project_id,
        "rev 5 synced after oversized refusal",
        |r| r.layouts.get(&thread_a).is_some_and(|l| l.revision == 5),
    );
    assert_eq!(synced_5.layouts[&thread_a], stored_5);

    for tid in [&trm_a1, &trm_a2, &trm_b1, &trm_proj, &trm_ephemeral] {
        steady.terminals().close(tid).unwrap();
    }
}

fn terminal_from_index(
    client: &Client,
    index_sub: SubscriptionId,
    terminal_id: &TerminalId,
) -> Option<TerminalRecord> {
    let (_, records) = client.environment_index(index_sub)?;
    let value = records.get(TERMINAL_RECORD_KIND, terminal_id.as_str())?;
    Some(serde_json::from_value(value.clone()).expect("valid TerminalRecord JSON"))
}

fn wait_for_terminal_state(
    client: &Client,
    index_sub: SubscriptionId,
    terminal_id: &TerminalId,
    what: &str,
    mut predicate: impl FnMut(&TerminalRecord) -> bool,
) -> TerminalRecord {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(record) = terminal_from_index(client, index_sub, terminal_id)
            && predicate(&record)
        {
            return record;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "timed out waiting for {what}");
        let _ = client
            .events()
            .recv_timeout(left.min(Duration::from_millis(50)));
    }
}

fn spawn_placed_script(
    steady: &stead_daemon::serve::RunningSteady,
    project_id: &ProjectId,
    thread_id: &ThreadId,
    cwd: &Path,
    script: &str,
    on_exit: TerminalOnExit,
    placement: TerminalPlacement,
) -> Result<TerminalRecord, stead_protocol::request::RequestError> {
    steady.terminals().spawn(SpawnTerminal {
        project_id: Some(project_id.clone()),
        thread_id: Some(thread_id.clone()),
        cwd: cwd.to_path_buf(),
        kind: TerminalKind::Command,
        command: TerminalCommand::Exec {
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".to_owned(), script.to_owned()],
            env_remove: Vec::new(),
            env: BTreeMap::new(),
        },
        ephemeral: false,
        on_exit,
        size: None,
        placement: Some(placement),
        on_ended: None,
    })
}

#[test]
fn terminal_placement_worktree_setup_on_exit_close_and_explicit_close_mutate_layout() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client_a, _) = home.connect();
    let (client_b, _) = home.connect();
    let sub_a = subscribe_index(&client_a);
    let sub_b = subscribe_index(&client_b);

    let project_id = add_project(&client_a, &repo);
    let thread_id = create_thread(&client_a, &repo, "workspace");

    // 1. ConversationPane placement succeeds atomically; a second ConversationPane placement is
    // refused without creating any Terminal or bumping revision.
    let conv_trm = spawn_placed_script(
        &steady,
        &project_id,
        &thread_id,
        &repo,
        "sleep 60",
        TerminalOnExit::Keep,
        TerminalPlacement::ConversationPane,
    )
    .unwrap();
    let after_conv = wait_for_open_items(
        &client_b,
        sub_b,
        &project_id,
        "conversation pane placed",
        |r| {
            r.layouts.get(&thread_id).is_some_and(|l| {
                l.revision == 1
                    && l.conversation_pane
                        .as_ref()
                        .is_some_and(|p| p.terminal == conv_trm.id && p.visible)
            })
        },
    );
    assert_eq!(after_conv.terminals, vec![conv_trm.id.clone()]);

    assert!(
        spawn_placed_script(
            &steady,
            &project_id,
            &thread_id,
            &repo,
            "sleep 60",
            TerminalOnExit::Keep,
            TerminalPlacement::ConversationPane,
        )
        .is_err()
    );
    // Refused placement left no Terminal behind and did not bump revision.
    assert_eq!(
        steady
            .database()
            .read(|conn| open_items::get(conn, &project_id))
            .unwrap()
            .unwrap(),
        after_conv
    );

    // Splitting the conversation Pane is refused cleanly too.
    assert!(
        spawn_placed_script(
            &steady,
            &project_id,
            &thread_id,
            &repo,
            "sleep 60",
            TerminalOnExit::Keep,
            TerminalPlacement::Split {
                target: conv_trm.id.clone(),
                direction: SplitDirection::Beside,
            },
        )
        .is_err()
    );

    // Ephemeral Terminal with a placement is refused.
    assert!(
        steady
            .terminals()
            .spawn(SpawnTerminal {
                project_id: Some(project_id.clone()),
                thread_id: Some(thread_id.clone()),
                cwd: repo.clone(),
                kind: TerminalKind::Command,
                command: TerminalCommand::Exec {
                    program: PathBuf::from("/bin/sh"),
                    args: vec!["-c".to_owned(), "sleep 60".to_owned()],
                    env_remove: Vec::new(),
                    env: BTreeMap::new(),
                },
                ephemeral: true,
                on_exit: TerminalOnExit::Close,
                size: None,
                placement: Some(TerminalPlacement::NewTab {
                    position: TabPosition::End,
                    tab_id: None,
                    name: None,
                }),
                on_ended: None,
            })
            .is_err()
    );

    // 2. NewTab placement + Split placement with `on_exit = "close"`.
    let tab_trm = spawn_placed_script(
        &steady,
        &project_id,
        &thread_id,
        &repo,
        "sleep 60",
        TerminalOnExit::Keep,
        TerminalPlacement::NewTab {
            position: TabPosition::End,
            tab_id: None,
            name: Some("main".to_owned()),
        },
    )
    .unwrap();

    let gate = repo.join("exit-split");
    let split_script = format!(
        "while [ ! -e '{}' ]; do sleep 0.02; done; exit 0",
        gate.display()
    );
    let split_trm = spawn_placed_script(
        &steady,
        &project_id,
        &thread_id,
        &repo,
        &split_script,
        TerminalOnExit::Close,
        TerminalPlacement::Split {
            target: tab_trm.id.clone(),
            direction: SplitDirection::Below,
        },
    )
    .unwrap();

    let after_split = wait_for_open_items(
        &client_b,
        sub_b,
        &project_id,
        "split terminal placed",
        |r| {
            r.layouts
                .get(&thread_id)
                .is_some_and(|l| l.revision == 3 && l.terminals().contains(&&split_trm.id))
        },
    );
    assert!(matches!(
        &after_split.layouts[&thread_id].tabs[0].kind,
        TabKind::Terminal {
            name: Some(name),
            root: LayoutNode::Split(_),
            ..
        } if name == "main"
    ));

    // When the `on_exit = "close"` split Terminal exits, Steady removes it from Open items and
    // collapses the split back to a single Pane in the Tab!
    fs::write(&gate, "go").unwrap();
    let after_auto_close = wait_for_open_items(
        &client_b,
        sub_b,
        &project_id,
        "on_exit close removed from layout",
        |r| !r.terminals.contains(&split_trm.id),
    );
    let collapsed_layout = &after_auto_close.layouts[&thread_id];
    assert_eq!(collapsed_layout.revision, 4);
    assert_eq!(
        collapsed_layout.terminals(),
        vec![&conv_trm.id, &tab_trm.id]
    );
    assert!(matches!(
        &collapsed_layout.tabs[0].kind,
        TabKind::Terminal {
            root: LayoutNode::Pane(pane),
            ..
        } if pane.pane == tab_trm.id
    ));

    // 3. Worktree setup Terminal hook opens as a new Tab in Open items.
    let (setup_tx, setup_rx) = mpsc::channel();
    let setup_trm = steady
        .terminals()
        .spawn_worktree_setup(SpawnWorktreeSetup {
            project_id: project_id.clone(),
            thread_id: Some(thread_id.clone()),
            worktree_id: None,
            cwd: repo.clone(),
            command: "echo setup-done; exit 0".to_owned(),
            on_exit: TerminalOnExit::Keep,
            tab_name: Some("setup".to_owned()),
            size: None,
            on_ended: Some(Box::new(move |reason| {
                let _ = setup_tx.send(reason);
            })),
        })
        .unwrap();
    let reason = setup_rx
        .recv_timeout(PATIENCE)
        .expect("setup command exited");
    assert_eq!(reason, TerminalEndReason::Exited { code: 0 });
    wait_for_terminal_state(&client_a, sub_a, &setup_trm.id, "setup ended", |r| {
        r.state
            == TerminalState::Ended {
                reason: TerminalEndReason::Exited { code: 0 },
            }
    });

    // Ended `on_exit = "keep"` setup Terminal stays in Open items and its Tab stays in the layout.
    let with_setup = wait_for_open_items(&client_b, sub_b, &project_id, "setup tab present", |r| {
        r.layouts
            .get(&thread_id)
            .is_some_and(|l| l.tabs.len() == 2 && l.terminals().contains(&&setup_trm.id))
    });
    assert!(with_setup.terminals.contains(&setup_trm.id));
    assert!(matches!(
        &with_setup.layouts[&thread_id].tabs[1].kind,
        TabKind::Terminal {
            name: Some(name),
            root: LayoutNode::Pane(pane),
            ..
        } if name == "setup" && pane.pane == setup_trm.id
    ));

    // 4. Explicitly closing both the ended setup Terminal and the running Tab Terminal removes
    // their Tabs and Terminals from Open items.
    steady.terminals().close(&setup_trm.id).unwrap();
    let after_close_setup = wait_for_open_items(
        &client_b,
        sub_b,
        &project_id,
        "closed setup tab removed",
        |r| !r.terminals.contains(&setup_trm.id),
    );
    assert_eq!(after_close_setup.layouts[&thread_id].tabs.len(), 1);

    steady.terminals().close(&tab_trm.id).unwrap();
    let after_close_tab = wait_for_open_items(
        &client_a,
        sub_a,
        &project_id,
        "closed terminal tab removed",
        |r| !r.terminals.contains(&tab_trm.id),
    );
    assert!(after_close_tab.layouts[&thread_id].tabs.is_empty());
    assert_eq!(
        after_close_tab.layouts[&thread_id].terminals(),
        vec![&conv_trm.id]
    );

    steady.terminals().close(&conv_trm.id).unwrap();
    let after_close_conv = wait_for_open_items(
        &client_a,
        sub_a,
        &project_id,
        "closed conversation pane removed",
        |r| r.terminals.is_empty(),
    );
    assert!(
        after_close_conv.layouts[&thread_id]
            .conversation_pane
            .is_none()
    );
}

#[test]
fn ended_keep_terminal_survives_restart_and_view_close_never_removes_open_items() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client_a, _) = home.connect();
    let (client_b, _) = home.connect();
    let sub_b = subscribe_index(&client_b);

    let project_id = add_project(&client_a, &repo);
    let thread_id = create_thread(&client_a, &repo, "persistent");

    // 1. Ended `on_exit = "keep"` Terminal stays in Open items and keeps its layout slot across
    // TerminalRestart.
    let kept = spawn_placed_script(
        &steady,
        &project_id,
        &thread_id,
        &repo,
        "echo finished; exit 0",
        TerminalOnExit::Keep,
        TerminalPlacement::ConversationPane,
    )
    .unwrap();
    wait_for_terminal_state(&client_b, sub_b, &kept.id, "kept terminal exited", |r| {
        r.state
            == TerminalState::Ended {
                reason: TerminalEndReason::Exited { code: 0 },
            }
    });
    let before_restart = wait_for_open_items(
        &client_b,
        sub_b,
        &project_id,
        "ended keep terminal stays in open_items",
        |r| {
            r.terminals == [kept.id.clone()]
                && r.layouts
                    .get(&thread_id)
                    .is_some_and(|l| l.terminals() == [&kept.id])
        },
    );

    // Restart via stead-client: layout slot and Open items entry remain intact.
    assert_eq!(
        request_ok(
            &client_a,
            RequestBody::TerminalRestart {
                terminal_id: kept.id.clone(),
            },
        ),
        ResponseBody::TerminalRestarted
    );
    let after_restart = steady
        .database()
        .read(|conn| open_items::get(conn, &project_id))
        .unwrap()
        .unwrap();
    assert_eq!(after_restart, before_restart);

    // 2. Open Views of Project, Thread, and Terminal stream on client_a, then close EVERY View
    // and disconnect client_a: Open items must be completely preserved!
    let running = spawn_placed_script(
        &steady,
        &project_id,
        &thread_id,
        &repo,
        "echo alive; sleep 60",
        TerminalOnExit::Keep,
        TerminalPlacement::NewTab {
            position: TabPosition::End,
            tab_id: None,
            name: Some("shell".to_owned()),
        },
    )
    .unwrap();
    let expected = wait_for_open_items(&client_b, sub_b, &project_id, "both terminals open", |r| {
        r.terminals == [kept.id.clone(), running.id.clone()]
            && r.layouts.get(&thread_id).is_some_and(|l| l.revision == 2)
    });

    let project_view = ViewedObject::Project {
        project_id: project_id.clone(),
    };
    let thread_view = ViewedObject::Thread {
        thread_id: thread_id.clone(),
    };
    request_ok(
        &client_a,
        RequestBody::ViewActivity {
            object: project_view.clone(),
            focused: true,
            last_input: ts(1_700_000_000_000),
        },
    );
    request_ok(
        &client_a,
        RequestBody::ViewActivity {
            object: thread_view.clone(),
            focused: true,
            last_input: ts(1_700_000_000_000),
        },
    );
    let term_sub = client_a.attach_terminal(running.id.clone(), TerminalSize::new(80, 24).unwrap());
    wait_for("terminal attached", || match next_event(&client_a) {
        ClientEvent::TerminalAttached {
            subscription_id, ..
        } if subscription_id == term_sub => Some(()),
        _ => None,
    });

    // Close Thread View, close Project View, detach Terminal View, and drop client_a completely.
    assert_eq!(
        request_ok(
            &client_a,
            RequestBody::ViewClose {
                object: thread_view.clone()
            }
        ),
        ResponseBody::ViewClosed
    );
    assert_eq!(
        request_ok(
            &client_a,
            RequestBody::ViewClose {
                object: project_view.clone()
            }
        ),
        ResponseBody::ViewClosed
    );
    client_a.unsubscribe(term_sub);
    drop(client_a);
    wait_for("all client_a views cleared", || {
        (!steady.view_activity().is_viewed(&thread_view)
            && !steady.view_activity().is_viewed(&project_view))
        .then_some(())
    });

    // Open items in SQLite and on Client B are untouched!
    assert_eq!(
        steady
            .database()
            .read(|conn| open_items::get(conn, &project_id))
            .unwrap()
            .unwrap(),
        expected
    );
    assert_eq!(
        open_items_from_index(&client_b, sub_b, &project_id),
        Some(expected.clone())
    );

    // Restart Steady: ended keep Terminal, running Terminal, and Thread layout all survive!
    drop(client_b);
    drop(steady);

    let steady = home.start(steady_options(&home));
    let (client_c, _) = home.connect();
    let sub_c = subscribe_index(&client_c);
    assert_eq!(
        open_items_from_index(&client_c, sub_c, &project_id),
        Some(expected)
    );

    steady.terminals().close(&kept.id).unwrap();
    steady.terminals().close(&running.id).unwrap();
}

#[test]
fn migration_backfills_open_items_for_existing_projects_threads_and_terminals() {
    let home = Home::new();
    let repo = home.paths().data.join("legacy-repo");
    init_git_repo(&repo);
    let paths = home.paths();
    paths.prepare().unwrap();

    let project_id = ProjectId::new("01HF7YAT00LEGACYP000000001");
    let thread_id = ThreadId::new("01HF7YAT00LEGACYT000000001");
    let terminal_id = TerminalId::new("01HF7YAT00LEGACYM000000001");

    // Seed database at schema version 11 (just before migration 12 added open_items tables).
    {
        let db = Database::open(
            &paths.database(),
            &paths.progress_note(),
            &MIGRATIONS[..11],
            ts(1_700_000_000_000),
            |_| (),
        )
        .unwrap();
        let repo_str = repo.to_string_lossy().into_owned();
        let pid = project_id.as_str().to_owned();
        let tid = thread_id.as_str().to_owned();
        let mid = terminal_id.as_str().to_owned();
        db.write(move |tx| {
            tx.execute(
                "INSERT INTO projects (id, path, found_by_root, missing) VALUES (?1, ?2, 0, 0)",
                [&pid, &repo_str],
            )?;
            tx.execute(
                "INSERT INTO threads (id, project_id, cwd, state, profile)
                 VALUES (?1, ?2, ?3, '\"idle\"', 'claude')",
                [&tid, &pid, &repo_str],
            )?;
            tx.execute(
                "INSERT INTO terminals
                 (id, project_id, thread_id, kind, on_exit, launch_cwd, command, cwd,
                  columns, rows, state, attachable, bell_count, output_count)
                 VALUES (?1, ?2, ?3, '\"shell\"', '\"keep\"', ?4, '{\"type\":\"shell\"}', ?4,
                         80, 24, '{\"type\":\"ended\",\"reason\":{\"type\":\"holder_lost\"}}',
                         1, 0, 0)",
                [&mid, &pid, &tid, &repo_str],
            )?;
            Ok(())
        })
        .unwrap();
    }

    // Starting Steady runs migration 12 and backfills the Environment index record in `resume()`.
    let _steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let sub = subscribe_index(&client);
    let record = open_items_from_index(&client, sub, &project_id)
        .expect("backfilled open_items record present in Environment index");
    assert_eq!(record.project_id, project_id);
    assert_eq!(record.threads, vec![thread_id.clone()]);
    assert_eq!(record.terminals, vec![terminal_id]);
    assert_eq!(
        record.layouts,
        BTreeMap::from([(thread_id, ThreadLayout::new())])
    );
}

#[test]
fn stale_cas_against_closed_terminal_returns_conflict_and_restart_handles_on_exit_close() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let sub = subscribe_index(&client);

    let project_id = add_project(&client, &repo);
    let thread_id = create_thread(&client, &repo, "cas-and-recovery");

    let trm_1 = spawn_placed_script(
        &steady,
        &project_id,
        &thread_id,
        &repo,
        "sleep 60",
        TerminalOnExit::Keep,
        TerminalPlacement::NewTab {
            position: TabPosition::End,
            tab_id: None,
            name: None,
        },
    )
    .unwrap();
    let trm_2 = spawn_placed_script(
        &steady,
        &project_id,
        &thread_id,
        &repo,
        "sleep 60",
        TerminalOnExit::Keep,
        TerminalPlacement::Split {
            target: trm_1.id.clone(),
            direction: SplitDirection::Beside,
        },
    )
    .unwrap();
    let before_close = wait_for_open_items(&client, sub, &project_id, "two split panes", |r| {
        r.layouts.get(&thread_id).is_some_and(|l| l.revision == 2)
    });
    let stale_layout = before_close.layouts[&thread_id].clone();
    let swap_op = LayoutOp::SwapPanes {
        pane: trm_1.id.clone(),
        with: trm_2.id.clone(),
    };
    let stale_edit = swap_op.apply(&stale_layout).unwrap();

    // Concurrently close trm_1 (bumps layout to rev 3 and removes trm_1 from DB).
    steady.terminals().close(&trm_1.id).unwrap();
    let after_close = wait_for_open_items(&client, sub, &project_id, "trm_1 closed", |r| {
        !r.terminals.contains(&trm_1.id)
    });
    assert_eq!(after_close.layouts[&thread_id].revision, 3);

    // Client's stale edit referencing the now-deleted trm_1 MUST return RevisionConflict (not
    // TerminalNotAllowed) so the client can re-apply and drop cleanly.
    let err = steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_id = thread_id.clone();
            move |tx| {
                open_items::edit_layout(
                    tx,
                    &project_id,
                    &thread_id,
                    2,
                    stale_edit,
                    ts(1_700_000_020_000),
                )
            }
        })
        .unwrap()
        .unwrap_err();
    let OpenItemsError::RevisionConflict { latest } = err else {
        panic!("expected RevisionConflict, got {err:?}");
    };
    assert_eq!(latest.revision, 3);
    assert!(matches!(swap_op.reapply(&latest), Reapplied::Dropped(_)));

    // Open an `on_exit = "close"` Terminal in a new Tab, stop Steady, let it exit while Steady is
    // down, then restart Steady: recovery must remove it from Open items and close its Tab.
    let gate = repo.join("exit-while-down");
    let exited_flag = repo.join("exited-while-down");
    let script = format!(
        "while [ ! -e '{}' ]; do sleep 0.02; done; touch '{}'; exit 0",
        gate.display(),
        exited_flag.display()
    );
    let one_shot = spawn_placed_script(
        &steady,
        &project_id,
        &thread_id,
        &repo,
        &script,
        TerminalOnExit::Close,
        TerminalPlacement::NewTab {
            position: TabPosition::End,
            tab_id: None,
            name: Some("oneshot".to_owned()),
        },
    )
    .unwrap();
    wait_for_open_items(&client, sub, &project_id, "oneshot tab open", |r| {
        r.terminals.contains(&one_shot.id)
            && r.layouts.get(&thread_id).is_some_and(|l| l.tabs.len() == 2)
    });

    // Stop Steady, trigger exit while Steady is down, wait until shell created marker file.
    drop(client);
    drop(steady);
    fs::write(&gate, "go").unwrap();
    wait_for("oneshot exited while Steady stopped", || {
        exited_flag.exists().then_some(())
    });

    // Restart Steady: recovered holder delivers Exit and removes one_shot from Open items & layout.
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let sub = subscribe_index(&client);
    let recovered = wait_for_open_items(
        &client,
        sub,
        &project_id,
        "oneshot removed after recovery",
        |r| !r.terminals.contains(&one_shot.id),
    );
    assert_eq!(recovered.layouts[&thread_id].tabs.len(), 1);
    assert_eq!(recovered.layouts[&thread_id].terminals(), vec![&trm_2.id]);

    // Explicitly closing the Thread from Open items removes it without deleting the Thread, and
    // reopening restores it; ProjectRemove { force: true } deletes Open items and keeps the Thread.
    steady.terminals().close(&trm_2.id).unwrap();
    wait_for_open_items(&client, sub, &project_id, "trm_2 closed", |r| {
        r.terminals.is_empty()
    });
    let closed = steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_id = thread_id.clone();
            move |tx| open_items::close_thread(tx, &project_id, &thread_id, ts(1_700_000_030_000))
        })
        .unwrap();
    assert!(closed);
    let after_close_thread = wait_for_open_items(
        &client,
        sub,
        &project_id,
        "thread closed from open items",
        |r| r.threads.is_empty() && r.layouts.is_empty(),
    );
    assert!(after_close_thread.threads.is_empty());

    // Thread still exists in ThreadList!
    let ResponseBody::ThreadList { threads } = request_ok(&client, RequestBody::ThreadList) else {
        panic!("expected ThreadList");
    };
    assert!(threads.iter().any(|t| t.id == thread_id));

    // Reopen it in Open items, then verify ProjectRemove { force: true } cleans up Open items.
    let reopened = steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_id = thread_id.clone();
            move |tx| open_items::open_thread(tx, &project_id, &thread_id, ts(1_700_000_031_000))
        })
        .unwrap()
        .unwrap();
    assert!(reopened);
    wait_for_open_items(&client, sub, &project_id, "thread reopened", |r| {
        r.threads == [thread_id.clone()]
    });

    request_ok(
        &client,
        RequestBody::ProjectRemove {
            project_id: project_id.clone(),
            force: true,
        },
    );
    wait_for_open_items_absent(
        &client,
        sub,
        &project_id,
        "project removed cleans up open_items",
    );
}

#[test]
fn standalone_db_hooks_open_worktree_setup_tab_and_guard_revision_overflow() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let sub = subscribe_index(&client);

    let project_id = add_project(&client, &repo);
    let thread_id = create_thread(&client, &repo, "db-hooks");

    // Spawn a non-ephemeral Terminal without placement, then place it via `open_worktree_setup_tab`.
    let trm_1 = spawn_sleeping_terminal(
        &steady,
        Some(project_id.clone()),
        Some(thread_id.clone()),
        &repo,
        false,
    );
    let (tab_id, layout_1) = steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_id = thread_id.clone();
            let trm_1 = trm_1.clone();
            move |tx| {
                open_items::open_worktree_setup_tab(
                    tx,
                    &project_id,
                    &thread_id,
                    &trm_1,
                    Some("worktree-setup".to_owned()),
                    ts(1_700_000_040_000),
                )
            }
        })
        .unwrap()
        .unwrap();
    assert_eq!(layout_1.revision, 1);
    assert_eq!(layout_1.tabs.len(), 1);
    assert_eq!(layout_1.tabs[0].id, tab_id);

    // Place a second Terminal right after `tab_id` via `place_terminal`.
    let trm_2 = spawn_sleeping_terminal(
        &steady,
        Some(project_id.clone()),
        Some(thread_id.clone()),
        &repo,
        false,
    );
    let custom_tab = TabId::new("tab_after_setup");
    let layout_2 = steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_id = thread_id.clone();
            let trm_2 = trm_2.clone();
            let tab_id = tab_id.clone();
            let custom_tab = custom_tab.clone();
            move |tx| {
                open_items::place_terminal(
                    tx,
                    &project_id,
                    &thread_id,
                    &trm_2,
                    TerminalPlacement::NewTab {
                        position: TabPosition::After(tab_id),
                        tab_id: Some(custom_tab),
                        name: None,
                    },
                    ts(1_700_000_041_000),
                )
            }
        })
        .unwrap()
        .unwrap();
    assert_eq!(layout_2.revision, 2);
    assert_eq!(layout_2.tabs[0].id, tab_id);
    assert_eq!(layout_2.tabs[1].id, custom_tab);

    // Guard revision overflow when stored revision is already at MAX_LAYOUT_REVISION (2^53 - 1).
    let mut at_max = layout_2.clone();
    at_max.revision = MAX_LAYOUT_REVISION;
    let at_max_json = serde_json::to_string(&at_max).unwrap();
    steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_id = thread_id.clone();
            move |tx| {
                tx.execute(
                    "UPDATE open_item_threads SET layout = ?3, revision = ?4
                     WHERE project_id = ?1 AND thread_id = ?2",
                    rusqlite::params![
                        project_id.as_str(),
                        thread_id.as_str(),
                        at_max_json,
                        MAX_LAYOUT_REVISION as i64,
                    ],
                )?;
                Ok(())
            }
        })
        .unwrap();

    let overflow_err = steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_id = thread_id.clone();
            move |tx| {
                open_items::edit_layout(
                    tx,
                    &project_id,
                    &thread_id,
                    MAX_LAYOUT_REVISION,
                    at_max,
                    ts(1_700_000_042_000),
                )
            }
        })
        .unwrap()
        .unwrap_err();
    assert_eq!(
        overflow_err,
        OpenItemsError::InvalidRevision(MAX_LAYOUT_REVISION + 1)
    );

    // Synced index still reflects rev 2 (never mutated on overflow).
    let synced = wait_for_open_items(&client, sub, &project_id, "rev 2 synced", |r| {
        r.layouts.get(&thread_id).is_some_and(|l| l.revision == 2)
    });
    assert_eq!(synced.layouts[&thread_id], layout_2);

    // `add_terminal` rejects a nonexistent Terminal and a Terminal owned by another Project.
    let repo_other = home.paths().data.join("repo-other");
    init_git_repo(&repo_other);
    let project_other = add_project(&client, &repo_other);
    let nonexistent = TerminalId::new("trm_missing");
    let missing_err = steady
        .database()
        .write({
            let project_id = project_id.clone();
            let nonexistent = nonexistent.clone();
            move |tx| open_items::add_terminal(tx, &project_id, &nonexistent, ts(1_700_000_043_000))
        })
        .unwrap()
        .unwrap_err();
    assert_eq!(missing_err, OpenItemsError::UnknownTerminal(nonexistent));

    let cross_project_err = steady
        .database()
        .write({
            let project_other = project_other.clone();
            let trm_1 = trm_1.clone();
            move |tx| open_items::add_terminal(tx, &project_other, &trm_1, ts(1_700_000_044_000))
        })
        .unwrap()
        .unwrap_err();
    assert_eq!(
        cross_project_err,
        OpenItemsError::UnknownTerminal(trm_1.clone())
    );

    steady.terminals().close(&trm_1).unwrap();
    steady.terminals().close(&trm_2).unwrap();
}

#[test]
fn failed_terminal_spawn_preserves_layout_revision_and_split_weights() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let sub = subscribe_index(&client);

    let project_id = add_project(&client, &repo);
    let thread_id = create_thread(&client, &repo, "split-weights");

    // Create a 2-pane horizontal split with weights [1.0, 1.0].
    let trm_1 = spawn_placed_script(
        &steady,
        &project_id,
        &thread_id,
        &repo,
        "sleep 60",
        TerminalOnExit::Keep,
        TerminalPlacement::NewTab {
            position: TabPosition::End,
            tab_id: None,
            name: None,
        },
    )
    .unwrap();
    let trm_2 = spawn_placed_script(
        &steady,
        &project_id,
        &thread_id,
        &repo,
        "sleep 60",
        TerminalOnExit::Keep,
        TerminalPlacement::Split {
            target: trm_1.id.clone(),
            direction: SplitDirection::Beside,
        },
    )
    .unwrap();
    let before = wait_for_open_items(&client, sub, &project_id, "2-pane split ready", |r| {
        r.layouts.get(&thread_id).is_some_and(|l| l.revision == 2)
    });
    drop(client);
    drop(steady);

    // Restart Steady with a broken `steady_binary` so `HolderClient::spawn` fails.
    let broken_steady = home.start(Options {
        steady_binary: home.paths().data.join("nonexistent-steady-binary"),
        ..steady_options(&home)
    });
    let (client, _) = home.connect();
    let sub = subscribe_index(&client);

    // Attempting to split `trm_1` again in the same direction fails during holder spawn.
    let err = spawn_placed_script(
        &broken_steady,
        &project_id,
        &thread_id,
        &repo,
        "sleep 60",
        TerminalOnExit::Keep,
        TerminalPlacement::Split {
            target: trm_1.id.clone(),
            direction: SplitDirection::Beside,
        },
    )
    .unwrap_err();
    assert_eq!(
        err.code,
        stead_protocol::request::ErrorCode::TerminalSpawnFailed
    );

    // Layout, revision, split weights ([1.0, 1.0]), and open Terminals must be completely unchanged!
    let after_db = broken_steady
        .database()
        .read(|conn| open_items::get(conn, &project_id))
        .unwrap()
        .unwrap();
    assert_eq!(after_db, before);
    assert_eq!(
        open_items_from_index(&client, sub, &project_id),
        Some(before)
    );

    broken_steady.terminals().close(&trm_1.id).unwrap();
    broken_steady.terminals().close(&trm_2.id).unwrap();
}

#[test]
fn deleting_a_thread_removes_it_and_its_terminals_from_open_items_preserving_siblings() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let sub = subscribe_index(&client);

    let project_id = add_project(&client, &repo);
    let thread_a = create_thread(&client, &repo, "to-delete");
    let thread_b = create_thread(&client, &repo, "sibling");

    let trm_a1 = spawn_placed_script(
        &steady,
        &project_id,
        &thread_a,
        &repo,
        "sleep 60",
        TerminalOnExit::Keep,
        TerminalPlacement::NewTab {
            position: TabPosition::End,
            tab_id: None,
            name: None,
        },
    )
    .unwrap();
    let trm_a2 = spawn_placed_script(
        &steady,
        &project_id,
        &thread_a,
        &repo,
        "sleep 60",
        TerminalOnExit::Keep,
        TerminalPlacement::Split {
            target: trm_a1.id.clone(),
            direction: SplitDirection::Beside,
        },
    )
    .unwrap();
    let trm_b1 = spawn_placed_script(
        &steady,
        &project_id,
        &thread_b,
        &repo,
        "sleep 60",
        TerminalOnExit::Keep,
        TerminalPlacement::ConversationPane,
    )
    .unwrap();
    let trm_proj = spawn_sleeping_terminal(&steady, Some(project_id.clone()), None, &repo, false);

    let before = wait_for_open_items(&client, sub, &project_id, "all items open", |r| {
        r.threads == [thread_a.clone(), thread_b.clone()]
            && r.terminals
                == [
                    trm_a1.id.clone(),
                    trm_a2.id.clone(),
                    trm_b1.id.clone(),
                    trm_proj.clone(),
                ]
    });
    let expected_b_layout = before.layouts[&thread_b].clone();

    // Bracket `db_threads::delete` with Environment index cursors inside the same transaction so
    // any pre-delete events still in flight on `client.events()` are ignored without a racy
    // `try_recv()` drain, while every change emitted by the deletion is inspected.
    let (before_seq, after_seq, deleted) = steady
        .database()
        .write({
            let thread_a = thread_a.clone();
            move |tx| {
                let before_seq = environment_index::head(tx)?.last_seq;
                let deleted = db_threads::delete(tx, &thread_a, ts(1_700_000_050_000))?;
                let after_seq = environment_index::head(tx)?.last_seq;
                Ok((before_seq, after_seq, deleted))
            }
        })
        .unwrap();
    assert!(deleted);
    assert!(after_seq > before_seq);

    let mut open_items_updates = 0usize;
    let mut observed_record = None;
    let deadline = Instant::now() + PATIENCE;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(
            !left.is_zero(),
            "timed out waiting for thread_a deletion in open_items (before_seq={before_seq}, after_seq={after_seq})"
        );
        let event = client.events().recv_timeout(left).unwrap_or_else(|error| {
            panic!(
                "timed out waiting for thread_a deletion in open_items (before_seq={before_seq}, after_seq={after_seq}): {error}"
            )
        });
        if let ClientEvent::EnvironmentIndexChange {
            subscription_id,
            cursor,
            change,
        } = event
            && subscription_id == sub
            && cursor.seq > before_seq
        {
            if cursor.seq <= after_seq {
                match change {
                    IndexChange::Upsert { record }
                        if record.kind == OPEN_ITEMS_RECORD_KIND
                            && record.key == project_id.as_str() =>
                    {
                        open_items_updates += 1;
                        observed_record = Some(
                            serde_json::from_value::<OpenItemsRecord>(record.value)
                                .expect("valid OpenItemsRecord JSON"),
                        );
                    }
                    IndexChange::Delete { kind, key }
                        if kind == OPEN_ITEMS_RECORD_KIND && key == project_id.as_str() =>
                    {
                        panic!(
                            "unexpected open_items delete for project {project_id} while sibling thread remains"
                        );
                    }
                    _ => {}
                }
            }
            if cursor.seq >= after_seq {
                break;
            }
        }
    }
    assert_eq!(
        open_items_updates, 1,
        "deleting a Thread with multiple Terminals should publish one open_items update"
    );
    let parsed = observed_record.expect("open_items upsert observed");
    assert_eq!(parsed.threads, vec![thread_b.clone()]);
    assert_eq!(parsed.terminals, vec![trm_b1.id.clone(), trm_proj.clone()]);
    assert_eq!(
        parsed.layouts,
        BTreeMap::from([(thread_b.clone(), expected_b_layout.clone())])
    );

    assert_eq!(
        steady
            .database()
            .read(|conn| open_items::get(conn, &project_id))
            .unwrap()
            .unwrap(),
        OpenItemsRecord {
            project_id: project_id.clone(),
            threads: vec![thread_b.clone()],
            terminals: vec![trm_b1.id.clone(), trm_proj.clone()],
            layouts: BTreeMap::from([(thread_b, expected_b_layout)]),
        }
    );

    steady.terminals().close(&trm_b1.id).unwrap();
    steady.terminals().close(&trm_proj).unwrap();
}

#[test]
fn open_items_layout_edit_compares_and_swaps_dedupes_and_validates() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client_a, _) = home.connect();
    let (client_b, _) = home.connect();
    let sub_a = subscribe_index(&client_a);
    let sub_b = subscribe_index(&client_b);

    let project_id = add_project(&client_a, &repo);
    let thread_a = create_thread(&client_a, &repo, "thread A");
    let thread_b = create_thread(&client_a, &repo, "thread B");

    let trm_a1 = spawn_sleeping_terminal(
        &steady,
        Some(project_id.clone()),
        Some(thread_a.clone()),
        &repo,
        false,
    );
    let trm_a2 = spawn_sleeping_terminal(
        &steady,
        Some(project_id.clone()),
        Some(thread_a.clone()),
        &repo,
        false,
    );
    let trm_b1 = spawn_sleeping_terminal(
        &steady,
        Some(project_id.clone()),
        Some(thread_b.clone()),
        &repo,
        false,
    );
    let trm_ephemeral = spawn_sleeping_terminal(
        &steady,
        Some(project_id.clone()),
        Some(thread_a.clone()),
        &repo,
        true,
    );

    let initial = wait_for_open_items(&client_a, sub_a, &project_id, "terminals ready", |r| {
        r.terminals.contains(&trm_a1)
            && r.terminals.contains(&trm_a2)
            && r.terminals.contains(&trm_b1)
    });
    let base = initial.layouts[&thread_a].clone();
    assert_eq!(base.revision, 0);

    // 1. Valid wire edit bumps revision to 1, syncs to client B, and dedupes by client_request_id.
    let tab_1 = TabId::new("tab_wire_01");
    let edit_1 = LayoutOp::OpenTab {
        tab: tab_1.clone(),
        terminal: trm_a1.clone(),
        position: TabPosition::End,
    }
    .apply(&base)
    .unwrap();
    let dedupe_id: stead_protocol::UuidV7 = "0191e4a0-0000-7000-8000-000000000101".parse().unwrap();
    let edit_1_body = RequestBody::OpenItemsLayoutEdit {
        project_id: project_id.clone(),
        thread_id: thread_a.clone(),
        base_revision: 0,
        layout: Box::new(edit_1),
    };
    let req_1 = client_a.request_with_client_request_id(edit_1_body.clone(), Some(dedupe_id));
    assert_eq!(
        outcome(&client_a, req_1),
        Outcome::Result(ResponseBody::OpenItemsLayoutEdited { revision: 1 })
    );
    // Repeat with the same client_request_id returns the exact same result without bumping revision.
    let req_1_dup = client_a.request_with_client_request_id(edit_1_body, Some(dedupe_id));
    assert_eq!(
        outcome(&client_a, req_1_dup),
        Outcome::Result(ResponseBody::OpenItemsLayoutEdited { revision: 1 })
    );

    let synced_1 = wait_for_open_items(&client_b, sub_b, &project_id, "rev 1 synced", |r| {
        r.layouts.get(&thread_a).is_some_and(|l| l.revision == 1)
    });
    assert_eq!(synced_1.layouts[&thread_a].terminals(), vec![&trm_a1]);

    // 2. Stale CAS base_revision returns OpenItemsLayoutConflict carrying the latest document;
    // re-applying onto `latest` succeeds with revision 2.
    let conv_op = LayoutOp::SetConversationPane {
        terminal: trm_a2.clone(),
    };
    let stale_doc = conv_op.apply(&base).unwrap();
    let conflict_req = client_b.request(RequestBody::OpenItemsLayoutEdit {
        project_id: project_id.clone(),
        thread_id: thread_a.clone(),
        base_revision: 0,
        layout: Box::new(stale_doc),
    });
    let latest = match outcome(&client_b, conflict_req) {
        Outcome::Result(ResponseBody::OpenItemsLayoutConflict { latest }) => *latest,
        other => panic!("expected OpenItemsLayoutConflict, got {other:?}"),
    };
    assert_eq!(latest.revision, 1);
    assert_eq!(latest, synced_1.layouts[&thread_a]);

    let Reapplied::Changed(rebased) = conv_op.reapply(&latest) else {
        panic!("expected Changed on reapply");
    };
    let retry_req = client_b.request(RequestBody::OpenItemsLayoutEdit {
        project_id: project_id.clone(),
        thread_id: thread_a.clone(),
        base_revision: latest.revision,
        layout: Box::new(rebased),
    });
    assert_eq!(
        outcome(&client_b, retry_req),
        Outcome::Result(ResponseBody::OpenItemsLayoutEdited { revision: 2 })
    );
    let synced_2 = wait_for_open_items(&client_a, sub_a, &project_id, "rev 2 synced", |r| {
        r.layouts.get(&thread_a).is_some_and(|l| l.revision == 2)
    });

    // 3. Validation failures return typed error codes.
    let unknown_proj = client_a.request(RequestBody::OpenItemsLayoutEdit {
        project_id: ProjectId::new("01NOPE00000000000000000000"),
        thread_id: thread_a.clone(),
        base_revision: 0,
        layout: Box::new(ThreadLayout::new()),
    });
    match outcome(&client_a, unknown_proj) {
        Outcome::Error(err) => assert_eq!(err.code, ErrorCode::UnknownProject),
        other => panic!("expected UnknownProject, got {other:?}"),
    }

    for forbidden in [
        trm_b1.clone(),
        trm_ephemeral.clone(),
        TerminalId::new("trm_missing"),
    ] {
        let bad = LayoutOp::SplitPane {
            pane: trm_a1.clone(),
            direction: SplitDirection::Beside,
            terminal: forbidden,
        }
        .apply(&synced_2.layouts[&thread_a])
        .unwrap();
        let req = client_a.request(RequestBody::OpenItemsLayoutEdit {
            project_id: project_id.clone(),
            thread_id: thread_a.clone(),
            base_revision: 2,
            layout: Box::new(bad),
        });
        match outcome(&client_a, req) {
            Outcome::Error(err) => assert_eq!(err.code, ErrorCode::InvalidLayout),
            other => panic!("expected InvalidLayout, got {other:?}"),
        }
    }

    // Oversized edit returns LayoutTooLarge and keeps the connection healthy.
    let mut oversized = synced_2.layouts[&thread_a].clone();
    oversized
        .extra
        .insert("pad".to_owned(), json!("x".repeat(MAX_RECORD_LEN)));
    let big_req = client_a.request(RequestBody::OpenItemsLayoutEdit {
        project_id: project_id.clone(),
        thread_id: thread_a.clone(),
        base_revision: 2,
        layout: Box::new(oversized),
    });
    match outcome(&client_a, big_req) {
        Outcome::Error(err) => assert_eq!(err.code, ErrorCode::LayoutTooLarge),
        other => panic!("expected LayoutTooLarge, got {other:?}"),
    }

    for tid in [&trm_a1, &trm_a2, &trm_b1, &trm_ephemeral] {
        steady.terminals().close(tid).unwrap();
    }
}

#[test]
fn layout_edits_keep_tabs_of_an_unknown_kind() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client_a, _) = home.connect();
    let (client_b, _) = home.connect();
    let sub_b = subscribe_index(&client_b);
    let project_id = add_project(&client_a, &repo);
    let thread_a = create_thread(&client_a, &repo, "thread A");
    let open = |placement| {
        let request = client_a.request(RequestBody::TerminalOpen(Box::new(TerminalOpen {
            thread_id: Some(thread_a.clone()),
            command: Some("sleep 60".to_owned()),
            placement: Some(placement),
            ..TerminalOpen::default()
        })));
        match outcome(&client_a, request) {
            Outcome::Result(ResponseBody::TerminalOpened { terminal_id }) => terminal_id,
            other => panic!("expected TerminalOpened, got {other:?}"),
        }
    };
    let trm_a1 = open(TerminalOpenPlacement::NewTab {
        position: NewTabPosition::End,
    });
    let trm_a2 = open(TerminalOpenPlacement::ConversationPane);
    let placed = wait_for_open_items(&client_b, sub_b, &project_id, "both placed", |r| {
        r.layouts.get(&thread_a).is_some_and(|l| l.revision == 2)
    });
    let tab_1 = placed.layouts[&thread_a].tabs[0].id.clone();

    // Adding an unknown Tab is refused with NonTerminalTabEdit.
    let browser_tab_id = TabId::new("tab_browser_wire");
    let with_browser_value = json!({
        "version": 1,
        "revision": 2,
        "conversation_pane": { "terminal": trm_a2.as_str(), "visible": true },
        "tabs": [
            { "id": tab_1.as_str(), "kind": "terminal", "name": null, "root": { "pane": trm_a1.as_str() } },
            { "id": browser_tab_id.as_str(), "kind": "browser", "url": "https://example.com", "zoom": 1.0 }
        ]
    });
    let with_browser: ThreadLayout = serde_json::from_value(with_browser_value).unwrap();
    let add_unknown_req = client_a.request(RequestBody::OpenItemsLayoutEdit {
        project_id: project_id.clone(),
        thread_id: thread_a.clone(),
        base_revision: 2,
        layout: Box::new(with_browser.clone()),
    });
    match outcome(&client_a, add_unknown_req) {
        Outcome::Error(err) => assert_eq!(err.code, ErrorCode::NonTerminalTabEdit),
        other => panic!("expected NonTerminalTabEdit on add, got {other:?}"),
    }

    // Seed the stored document with the unknown Tab (having float `zoom: 1.0`).
    steady
        .database()
        .write({
            let project_id = project_id.clone();
            let thread_a = thread_a.clone();
            let doc_json = serde_json::to_string(&with_browser).unwrap();
            move |tx| {
                tx.execute(
                    "UPDATE open_item_threads SET layout = ?3, revision = 2 WHERE project_id = ?1 AND thread_id = ?2",
                    [project_id.as_str(), thread_a.as_str(), &doc_json],
                )?;
                Ok(())
            }
        })
        .unwrap();

    // Changing the unknown Tab is refused with NonTerminalTabEdit.
    let changed_browser: ThreadLayout = serde_json::from_value(json!({
        "version": 1,
        "revision": 2,
        "conversation_pane": { "terminal": trm_a2.as_str(), "visible": true },
        "tabs": [
            { "id": tab_1.as_str(), "kind": "terminal", "name": null, "root": { "pane": trm_a1.as_str() } },
            { "id": browser_tab_id.as_str(), "kind": "browser", "url": "https://evil.example", "zoom": 1.0 }
        ]
    }))
    .unwrap();
    let change_req = client_a.request(RequestBody::OpenItemsLayoutEdit {
        project_id: project_id.clone(),
        thread_id: thread_a.clone(),
        base_revision: 2,
        layout: Box::new(changed_browser),
    });
    match outcome(&client_a, change_req) {
        Outcome::Error(err) => assert_eq!(err.code, ErrorCode::NonTerminalTabEdit),
        other => panic!("expected NonTerminalTabEdit on change, got {other:?}"),
    }

    // Removing the unknown Tab is refused with NonTerminalTabEdit.
    let mut removed_browser = with_browser.clone();
    removed_browser.tabs.remove(1);
    let remove_req = client_a.request(RequestBody::OpenItemsLayoutEdit {
        project_id: project_id.clone(),
        thread_id: thread_a.clone(),
        base_revision: 2,
        layout: Box::new(removed_browser),
    });
    match outcome(&client_a, remove_req) {
        Outcome::Error(err) => assert_eq!(err.code, ErrorCode::NonTerminalTabEdit),
        other => panic!("expected NonTerminalTabEdit on remove, got {other:?}"),
    }

    // Moving the unknown Tab is allowed, and even if a JS client serializes `zoom: 1.0` as `1`,
    // Steady preserves the stored `1.0` verbatim in SQLite!
    let moved_from_js: ThreadLayout = serde_json::from_value(json!({
        "version": 1,
        "revision": 2,
        "conversation_pane": { "terminal": trm_a2.as_str(), "visible": true },
        "tabs": [
            { "id": browser_tab_id.as_str(), "kind": "browser", "url": "https://example.com", "zoom": 1 },
            { "id": tab_1.as_str(), "kind": "terminal", "name": null, "root": { "pane": trm_a1.as_str() } }
        ]
    }))
    .unwrap();
    let move_req = client_a.request(RequestBody::OpenItemsLayoutEdit {
        project_id: project_id.clone(),
        thread_id: thread_a.clone(),
        base_revision: 2,
        layout: Box::new(moved_from_js),
    });
    assert_eq!(
        outcome(&client_a, move_req),
        Outcome::Result(ResponseBody::OpenItemsLayoutEdited { revision: 3 })
    );
    let stored_after_move = steady
        .database()
        .read(|conn| open_items::thread_layout(conn, &project_id, &thread_a))
        .unwrap()
        .unwrap();
    assert_eq!(stored_after_move.revision, 3);
    assert_eq!(stored_after_move.tabs[0].id, browser_tab_id);
    assert_eq!(stored_after_move.tabs[1].id, tab_1);
    // Stored JSON kept `1.0` (f64) rather than overwriting with integer `1`.
    let stored_browser_json = serde_json::to_value(&stored_after_move.tabs[0]).unwrap();
    assert!(
        stored_browser_json["zoom"].is_f64(),
        "expected stored unknown Tab float `1.0` to be preserved verbatim, got {stored_browser_json}"
    );

    // Steady's own atomic edits (wire `terminal_open` after the unknown Tab + closing `trm_a1`)
    // keep the unknown Tab untouched in place.
    let trm_after_unknown = open(TerminalOpenPlacement::NewTab {
        position: NewTabPosition::After {
            tab_id: browser_tab_id.clone(),
        },
    });
    let after_open = wait_for_open_items(
        &client_b,
        sub_b,
        &project_id,
        "steady open kept unknown tab",
        |r| {
            r.layouts.get(&thread_a).is_some_and(|l| {
                l.revision == 4 && l.tabs.len() == 3 && l.tabs[0].id == browser_tab_id
            })
        },
    );
    assert_eq!(after_open.layouts[&thread_a].tabs[2].id, tab_1);

    let close_req = client_a.request(RequestBody::TerminalClose {
        terminal_id: trm_a1.clone(),
    });
    assert_eq!(
        outcome(&client_a, close_req),
        Outcome::Result(ResponseBody::TerminalClosed)
    );
    let after_steady_close = wait_for_open_items(
        &client_b,
        sub_b,
        &project_id,
        "steady close kept unknown tab",
        |r| !r.terminals.contains(&trm_a1),
    );
    assert_eq!(after_steady_close.layouts[&thread_a].revision, 5);
    assert_eq!(after_steady_close.layouts[&thread_a].tabs.len(), 2);
    assert_eq!(
        after_steady_close.layouts[&thread_a].tabs[0].id,
        browser_tab_id
    );

    for tid in [&trm_after_unknown, &trm_a2] {
        steady.terminals().close(tid).unwrap();
    }
}
