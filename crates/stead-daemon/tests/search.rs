//! Seam 1 tests for Thread log FTS5 search (`thread_search`): indexing and exclusions,
//! diacritic/operator handling, `< 3`-character capped fallback, filters (Project, Harness, kind,
//! origin), archived/migrated/workflow/Subagent content, snippets drawn from the log, deletion
//! cleanup, and backfill from pre-search databases.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::claude::{FakeClaude, Follower, on_profile};
use common::pi::{FakePi, pi_scenario};
use common::{Home, outcome};
use serde_json::json;
use stead_daemon::database::{Database, MIGRATIONS, thread_log, threads as db_threads};
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{Action, Scenario, SubagentSpec, TurnSpec};
use stead_protocol::Timestamp;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{
    Outcome, RequestBody, ResponseBody, SearchItemKind, ThreadSearchHit,
};
use stead_protocol::thread::{AccessLevel, RunId, Thread, ThreadParent, ThreadState};
use stead_protocol::thread_log::{
    EntryBody, Item, ItemId, ItemKind, ItemStatus, Origin, Patch, SubagentId, ThreadId, ToolCallId,
    ToolKind,
};

struct TempRepo {
    root: PathBuf,
}

impl TempRepo {
    fn new(name: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "ssr-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let output = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["init"])
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        assert!(output.status.success());
        let root = fs::canonicalize(&root).unwrap();
        Self { root }
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

fn add_project(client: &stead_client::Client, path: &Path) -> ProjectId {
    let req = client.request(RequestBody::ProjectAdd {
        path: path.to_str().unwrap().to_owned(),
        title: None,
    });
    match outcome(client, req) {
        Outcome::Result(ResponseBody::ProjectAdded { project }) => project.id,
        other => panic!("expected ProjectAdded, got {other:?}"),
    }
}

fn create_thread_in(home: &Home, cwd: &Path, profile: &str) -> Follower {
    let (client, _) = home.connect();
    let req = client.request(RequestBody::ThreadCreate {
        cwd: cwd.to_str().unwrap().to_owned(),
        title: Some(format!("Thread on {profile}")),
        options: Some(Box::new(on_profile(profile))),
        workspace: None,
    });
    match outcome(&client, req) {
        Outcome::Result(ResponseBody::ThreadCreated { thread }) => {
            Follower::follow(client, thread.id)
        }
        other => panic!("expected ThreadCreated, got {other:?}"),
    }
}

fn search(
    client: &stead_client::Client,
    query: &str,
    project_id: Option<ProjectId>,
    harness: Option<&str>,
    kinds: Vec<SearchItemKind>,
    origin: Option<Origin>,
    limit: Option<u32>,
) -> (Vec<ThreadSearchHit>, bool) {
    let req = client.request(RequestBody::ThreadSearch {
        query: query.to_owned(),
        project_id,
        harness: harness.map(str::to_owned),
        kinds,
        origin,
        limit,
    });
    match outcome(client, req) {
        Outcome::Result(ResponseBody::ThreadSearchResults { hits, truncated }) => (hits, truncated),
        other => panic!("expected ThreadSearchResults, got {other:?}"),
    }
}

fn append_item(
    db: &Database,
    thread_id: &ThreadId,
    id: &str,
    origin: Origin,
    scope: Option<SubagentId>,
    kind: ItemKind,
) {
    let now = Timestamp::from_unix_millis(1_700_000_000_100).unwrap();
    let thread_id = thread_id.clone();
    let id = ItemId::new(id);
    db.write(move |tx| {
        thread_log::append(
            tx,
            &thread_id,
            thread_log::NewEntry {
                timestamp: now,
                turn_id: None,
                body: EntryBody::Create {
                    item: Item {
                        id,
                        turn_id: None,
                        scope,
                        session_index: 0,
                        anchor: None,
                        origin,
                        rewound_by: None,
                        resolution: None,
                        kind,
                    },
                },
            },
        )?;
        Ok(())
    })
    .unwrap();
}

#[test]
fn indexes_completed_items_subagents_and_inputs_while_excluding_output_and_reasoning() {
    let home = Home::new();
    let subagent = SubagentSpec {
        task_id: "agent_srch".to_owned(),
        tool_use_id: "toolu_agent".to_owned(),
        description: "Audit subagent task".to_owned(),
        subagent_type: Some("Explore".to_owned()),
        prompt: Some("Find subprompt_unique in codebase".to_owned()),
        is_backgrounded: false,
        actions: vec![Action::text(["submsg_unique from child"])],
        status: "completed".to_owned(),
        summary: "subresult_fallback_only".to_owned(),
        summary_is_report: false,
        report_message_uuids: Vec::new(),
    };
    let subagent_result_only = SubagentSpec {
        task_id: "agent_res".to_owned(),
        tool_use_id: "toolu_agent_res".to_owned(),
        description: "Result only worker".to_owned(),
        subagent_type: Some("Explore".to_owned()),
        prompt: None,
        is_backgrounded: false,
        actions: Vec::new(),
        status: "completed".to_owned(),
        summary: "subresult_unique_summary".to_owned(),
        summary_is_report: true,
        report_message_uuids: Vec::new(),
    };
    let scenario = Scenario::claude().with_turn(
        TurnSpec::new()
            .with_action(Action::thinking(["secret_reasoning_never_indexed"]))
            .with_action(Action::text(["alpha_assistant ", "beta_CAFÉ_token"]))
            .with_action(Action::tool_use(
                "toolu_cmd",
                "Bash",
                json!({ "command": "toolinput_needle \"quoted\" a-b*c" }),
            ))
            .with_action(Action::tool_result(
                "toolu_cmd",
                json!("secret_tool_output_never_indexed"),
                false,
            ))
            .with_action(Action::tool_use(
                "toolu_agent",
                "Agent",
                json!({ "prompt": "agenttool_prompt_needle" }),
            ))
            .with_action(Action::Subagent(subagent))
            .with_action(Action::tool_result("toolu_agent", json!("done"), false))
            .with_action(Action::tool_use(
                "toolu_agent_res",
                "Agent",
                json!({ "description": "Result only worker" }),
            ))
            .with_action(Action::Subagent(subagent_result_only))
            .with_action(Action::tool_result("toolu_agent_res", json!("ok"), false)),
    );
    FakeClaude::install(&home, &scenario);
    let steady = home.start(options(&home));
    let (client, _) = home.connect();
    let repo = TempRepo::new("idx");
    let project_id = add_project(&client, repo.path());
    let thread = create_thread_in(&home, repo.path(), "claude");
    thread.send("user_needle_prompt");
    thread.wait_for_turns(1);

    // Exclusions: tool output and reasoning are never indexed.
    assert!(
        search(
            &client,
            "secret_tool_output_never_indexed",
            None,
            None,
            vec![],
            None,
            None
        )
        .0
        .is_empty()
    );
    assert!(
        search(
            &client,
            "secret_reasoning_never_indexed",
            None,
            None,
            vec![],
            None,
            None
        )
        .0
        .is_empty()
    );

    // User message.
    let (hits, _) = search(
        &client,
        "user_needle_prompt",
        None,
        None,
        vec![],
        None,
        None,
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].thread_id, thread.thread_id);
    assert_eq!(hits[0].kind, SearchItemKind::UserMessage);
    assert_eq!(hits[0].origin, Origin::Live);
    assert_eq!(hits[0].project_id.as_ref(), Some(&project_id));
    assert_eq!(hits[0].harness.as_deref(), Some("claude"));

    // Streamed assistant message + diacritic/case folding.
    let (hits, _) = search(&client, "beta_cafe_token", None, None, vec![], None, None);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].kind, SearchItemKind::AssistantMessage);
    assert!(hits[0].snippet.contains("beta_CAFÉ_token"));

    // Tool-call input with quotes and FTS5 operator characters.
    let (hits, _) = search(
        &client,
        "\"quoted\" a-b*c",
        None,
        None,
        vec![SearchItemKind::ToolCall],
        None,
        None,
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].kind, SearchItemKind::ToolCall);
    assert!(hits[0].snippet.contains("toolinput_needle"));
    assert!(!hits[0].snippet.contains("secret_tool_output_never_indexed"));

    // Subagent prompt via tool call input.
    let (hits, _) = search(
        &client,
        "agenttool_prompt_needle",
        None,
        None,
        vec![],
        None,
        None,
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].kind, SearchItemKind::ToolCall);

    // Subagent prompt directly on SubagentStarted item (when Harness provides it).
    let (hits, _) = search(&client, "subprompt_unique", None, None, vec![], None, None);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].kind, SearchItemKind::SubagentPrompt);

    // Subagent streamed message (scoped AssistantMessage).
    let (hits, _) = search(&client, "submsg_unique", None, None, vec![], None, None);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].kind, SearchItemKind::AssistantMessage);
    assert!(hits[0].scope.is_some());

    // Subagent result fallback (written as scoped AssistantMessage when child emitted none).
    let (hits, _) = search(
        &client,
        "subresult_unique_summary",
        None,
        None,
        vec![],
        None,
        None,
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].kind, SearchItemKind::AssistantMessage);
    assert!(hits[0].scope.is_some());

    // Plan indexing and replacement via Patch::SetPlan (old text stops matching, new text matches).
    let plan_id = ItemId::new("plan-item-1");
    let now = home.now();
    steady
        .database()
        .write({
            let thread_id = thread.thread_id.clone();
            let plan_id = plan_id.clone();
            move |tx| {
                thread_log::append(
                    tx,
                    &thread_id,
                    thread_log::NewEntry {
                        timestamp: now,
                        turn_id: None,
                        body: EntryBody::Create {
                            item: Item {
                                id: plan_id.clone(),
                                turn_id: None,
                                scope: None,
                                session_index: 0,
                                anchor: None,
                                origin: Origin::Live,
                                rewound_by: None,
                                resolution: None,
                                kind: ItemKind::Plan {
                                    text: "initial_plan_v1_marker".to_owned(),
                                },
                            },
                        },
                    },
                )?;
                thread_log::append(
                    tx,
                    &thread_id,
                    thread_log::NewEntry {
                        timestamp: now,
                        turn_id: None,
                        body: EntryBody::Patch {
                            item_id: plan_id,
                            patch: Patch::SetPlan {
                                text: "revised_plan_v2_marker".to_owned(),
                            },
                        },
                    },
                )?;
                Ok(())
            }
        })
        .unwrap();

    assert!(
        search(
            &client,
            "initial_plan_v1_marker",
            None,
            None,
            vec![],
            None,
            None
        )
        .0
        .is_empty()
    );
    let (hits, _) = search(
        &client,
        "revised_plan_v2_marker",
        None,
        None,
        vec![SearchItemKind::Plan],
        None,
        None,
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].kind, SearchItemKind::Plan);

    // Incomplete ToolCall is not indexed until terminal SetStatus.
    let pending_call_id = ItemId::new("pending-tool-1");
    append_item(
        steady.database(),
        &thread.thread_id,
        pending_call_id.as_str(),
        Origin::Live,
        None,
        ItemKind::ToolCall {
            call_id: ToolCallId::new("call_pending"),
            tool_name: "Bash".to_owned(),
            tool_kind: ToolKind::Command,
            input: json!({ "command": "pending_tool_input_needle" }),
            title: "pending".to_owned(),
            output: String::new(),
            status: ItemStatus::InProgress,
        },
    );
    assert!(
        search(
            &client,
            "pending_tool_input_needle",
            None,
            None,
            vec![],
            None,
            None
        )
        .0
        .is_empty()
    );
    steady
        .database()
        .write({
            let thread_id = thread.thread_id.clone();
            move |tx| {
                thread_log::append(
                    tx,
                    &thread_id,
                    thread_log::NewEntry {
                        timestamp: now,
                        turn_id: None,
                        body: EntryBody::Patch {
                            item_id: pending_call_id,
                            patch: Patch::SetStatus {
                                status: ItemStatus::Completed,
                            },
                        },
                    },
                )?;
                Ok(())
            }
        })
        .unwrap();
    let (hits, _) = search(
        &client,
        "pending_tool_input_needle",
        None,
        None,
        vec![SearchItemKind::ToolCall],
        None,
        None,
    );
    assert_eq!(hits.len(), 1);
}

#[test]
fn filters_short_queries_archived_workflow_migrated_and_deletion_cleanup() {
    let home = Home::new();
    home.configure("[profiles.claude]\nharness = \"claude\"\n\n[profiles.pi]\nharness = \"pi\"\n");
    FakeClaude::install(
        &home,
        &Scenario::claude()
            .with_turn(TurnSpec::new().with_action(Action::text(["shared_filter_token qx"]))),
    );
    FakePi::install(&home, &pi_scenario(&["shared_filter_token qx"]));
    let steady = home.start(options(&home));
    let (client, _) = home.connect();

    let repo_a = TempRepo::new("flt-a");
    let repo_b = TempRepo::new("flt-b");
    let project_a = add_project(&client, repo_a.path());
    let project_b = add_project(&client, repo_b.path());

    let claude_thread = create_thread_in(&home, repo_a.path(), "claude");
    claude_thread.send("hello from claude");
    claude_thread.wait_for_turns(1);

    let pi_thread = create_thread_in(&home, repo_b.path(), "pi");
    pi_thread.send("hello from pi");
    pi_thread.wait_for_turns(1);

    // Archive claude_thread: must stay searchable and report archived = true.
    let archive_req = client.request(RequestBody::ThreadArchive {
        thread_id: claude_thread.thread_id.clone(),
    });
    assert_eq!(
        outcome(&client, archive_req),
        Outcome::Result(ResponseBody::ThreadArchived)
    );

    // Add a workflow Thread and a migrated/external item to verify all origins and Thread parents.
    let workflow_thread_id = ThreadId::new("01KCRT0000WFTHREAD00000001");
    let now = home.now();
    steady
        .database()
        .write({
            let workflow_thread_id = workflow_thread_id.clone();
            let project_a = project_a.clone();
            move |tx| {
                db_threads::create(
                    tx,
                    &Thread {
                        id: workflow_thread_id,
                        project_id: Some(project_a),
                        cwd: "/".to_owned(),
                        title: Some("Workflow step".to_owned()),
                        state: ThreadState::Idle,
                        profile: "claude".to_owned(),
                        model: None,
                        effort: None,
                        model_options: BTreeMap::new(),
                        access_level: AccessLevel::FullAccess,
                        plan_mode: false,
                        parent: Some(Box::new(ThreadParent::Step {
                            run_id: RunId::new("01KCRT00000000RVN000000001"),
                            step: "audit".to_owned(),
                        })),
                    },
                    now,
                )?;
                Ok(())
            }
        })
        .unwrap();
    append_item(
        steady.database(),
        &workflow_thread_id,
        "wf-msg-1",
        Origin::Migrated,
        None,
        ItemKind::UserMessage {
            text: "shared_filter_token qx migrated workflow".to_owned(),
            attachments: Vec::new(),
            withdrawn: false,
            sender: None,
        },
    );
    append_item(
        steady.database(),
        &pi_thread.thread_id,
        "pi-ext-1",
        Origin::External,
        None,
        ItemKind::UserMessage {
            text: "shared_filter_token qx external".to_owned(),
            attachments: Vec::new(),
            withdrawn: false,
            sender: None,
        },
    );

    // Unfiltered finds all 4 matching items across archived, active, workflow, migrated, external.
    let (all, _) = search(
        &client,
        "shared_filter_token",
        None,
        None,
        vec![],
        None,
        None,
    );
    assert_eq!(all.len(), 4);
    assert!(
        all.iter()
            .any(|h| h.thread_id == claude_thread.thread_id && h.archived)
    );
    assert!(
        all.iter()
            .any(|h| h.thread_id == workflow_thread_id && h.origin == Origin::Migrated)
    );

    // Project filter.
    let (proj_a, _) = search(
        &client,
        "shared_filter_token",
        Some(project_a.clone()),
        None,
        vec![],
        None,
        None,
    );
    assert_eq!(proj_a.len(), 2);
    assert!(
        proj_a
            .iter()
            .all(|h| h.project_id.as_ref() == Some(&project_a))
    );

    // Harness filter.
    let (only_pi, _) = search(
        &client,
        "shared_filter_token",
        None,
        Some("pi"),
        vec![],
        None,
        None,
    );
    assert_eq!(only_pi.len(), 2);
    assert!(only_pi.iter().all(|h| h.harness.as_deref() == Some("pi")));

    // Origin filter.
    let (only_migrated, _) = search(
        &client,
        "shared_filter_token",
        None,
        None,
        vec![],
        Some(Origin::Migrated),
        None,
    );
    assert_eq!(only_migrated.len(), 1);
    assert_eq!(only_migrated[0].thread_id, workflow_thread_id);

    // Combined filters: project + harness + kind + origin.
    let (combined, _) = search(
        &client,
        "shared_filter_token",
        Some(project_b),
        Some("pi"),
        vec![SearchItemKind::UserMessage],
        Some(Origin::External),
        None,
    );
    assert_eq!(combined.len(), 1);
    assert_eq!(combined[0].thread_id, pi_thread.thread_id);

    // <3-character fallback obeys filters and truncation.
    let (short_hits, short_truncated) = search(&client, "qx", None, None, vec![], None, Some(2));
    assert!(short_truncated);
    assert_eq!(short_hits.len(), 2);
    let (short_pi, _) = search(
        &client,
        "qx",
        None,
        Some("pi"),
        vec![SearchItemKind::AssistantMessage],
        None,
        None,
    );
    assert_eq!(short_pi.len(), 1);
    assert_eq!(short_pi[0].thread_id, pi_thread.thread_id);

    // Decomposed 3-scalar-value query that folds to 2 characters (`e\u{0301}a` -> `ea`) must
    // route through the short-query fallback instead of returning 0 FTS5 trigram hits.
    append_item(
        steady.database(),
        &pi_thread.thread_id,
        "pi-decomp-1",
        Origin::Live,
        None,
        ItemKind::UserMessage {
            text: "éa".to_owned(),
            attachments: Vec::new(),
            withdrawn: false,
            sender: None,
        },
    );
    let (decomp_hits, _) = search(&client, "e\u{0301}a", None, None, vec![], None, None);
    assert!(
        decomp_hits
            .iter()
            .any(|h| h.item_id.as_str() == "pi-decomp-1")
    );

    // Queries consisting solely of combining marks (or combining marks separated by whitespace)
    // fold to empty/blank and must return zero hits instead of matching every indexed item.
    for query in ["\u{0301}", "\u{0300}\u{0301}", "\u{0301} \u{0302}"] {
        let (hits, truncated) = search(&client, query, None, None, vec![], None, None);
        assert!(hits.is_empty(), "query {query:?} matched {hits:?}");
        assert!(!truncated, "query {query:?} reported truncated");
    }

    // Multi-line / repeated-space matches past char 200 center the snippet on the match.
    let long_multiline = format!(
        "{} line_one_marker\nline_two_marker {}",
        "prefix ".repeat(35),
        "suffix ".repeat(35)
    );
    append_item(
        steady.database(),
        &pi_thread.thread_id,
        "pi-multiline-1",
        Origin::Live,
        None,
        ItemKind::UserMessage {
            text: long_multiline,
            attachments: Vec::new(),
            withdrawn: false,
            sender: None,
        },
    );
    let (nl_hits, _) = search(
        &client,
        "line_one_marker\nline_two_marker",
        None,
        None,
        vec![],
        None,
        None,
    );
    assert_eq!(nl_hits.len(), 1);
    assert!(
        nl_hits[0]
            .snippet
            .contains("line_one_marker line_two_marker"),
        "snippet did not center on match: {:?}",
        nl_hits[0].snippet
    );

    // Deleting a Thread removes its FTS5 rows and hits while leaving others intact.
    let del_req = client.request(RequestBody::ThreadDelete {
        thread_id: claude_thread.thread_id.clone(),
        remove_worktree: false,
    });
    assert_eq!(
        outcome(&client, del_req),
        Outcome::Result(ResponseBody::ThreadDeleted)
    );
    let (after_del, _) = search(
        &client,
        "shared_filter_token",
        None,
        None,
        vec![],
        None,
        None,
    );
    assert_eq!(after_del.len(), 3);
    assert!(
        after_del
            .iter()
            .all(|h| h.thread_id != claude_thread.thread_id)
    );
}

#[test]
fn backfill_indexes_pre_existing_logs_after_migrating_from_v26() {
    let home = Home::new();
    let paths = home.paths();
    paths.prepare().unwrap();
    let thread_id = ThreadId::new("01KCRT0000PRE27THREAD00001");
    let now = Timestamp::from_unix_millis(1_700_000_000_000).unwrap();
    {
        let db = Database::open(
            &paths.database(),
            &paths.progress_note(),
            &MIGRATIONS[..26],
            now,
            |_| (),
        )
        .unwrap();
        let entry = stead_protocol::thread_log::Entry {
            seq: 1,
            timestamp: now,
            turn_id: None,
            body: EntryBody::Create {
                item: Item {
                    id: ItemId::new("pre-msg-1"),
                    turn_id: None,
                    scope: None,
                    session_index: 0,
                    anchor: None,
                    origin: Origin::Migrated,
                    rewound_by: None,
                    resolution: None,
                    kind: ItemKind::UserMessage {
                        text: "legacy_backfill_needle".to_owned(),
                        attachments: Vec::new(),
                        withdrawn: false,
                        sender: None,
                    },
                },
            },
        };
        let encoded = serde_json::to_string(&entry).unwrap();
        let thread_id = thread_id.clone();
        db.write(move |tx| {
            db_threads::create(
                tx,
                &Thread {
                    id: thread_id.clone(),
                    project_id: None,
                    cwd: "/".to_owned(),
                    title: Some("Pre-27".to_owned()),
                    state: ThreadState::Idle,
                    profile: "claude".to_owned(),
                    model: None,
                    effort: None,
                    model_options: BTreeMap::new(),
                    access_level: AccessLevel::FullAccess,
                    plan_mode: false,
                    parent: None,
                },
                now,
            )?;
            tx.execute(
                "INSERT INTO thread_log (thread_id, seq, entry) VALUES (?1, 1, ?2)",
                rusqlite::params![thread_id.as_str(), encoded],
            )?;
            Ok(())
        })
        .unwrap();
    }

    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let (hits, _) = search(
        &client,
        "legacy_backfill_needle",
        None,
        Some("claude"),
        vec![SearchItemKind::UserMessage],
        Some(Origin::Migrated),
        None,
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].thread_id, thread_id);
}
