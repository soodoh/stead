//! Seam 1 tests for Thread lifecycle (#199): Pin/Unpin, manual and automatic Archive
//! (inactivity, PR merge/close, end-of-step hook), deferral on `waiting_on_user`, working Turns,
//! non-ephemeral foreground Terminals (ignoring ephemeral Terminals), reported Background work
//! (`NotReported` counts as none), unfinished Delegated threads, owner vs Stead activity,
//! Delete (checkpoint ref cleanup + `DeletedThreadSink` hook), synced Drafts, rename
//! (`title_user_set`), and the shared read watermark.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::pi::{FakePi, pi_scenario};
use common::{Home, PATIENCE, outcome, wait_for};
use rusqlite::Connection;
use serde_json::Value;
use stead_client::Client;
use stead_daemon::checkpoints::git::{list_refs, ref_commit};
use stead_daemon::database::links::{self, BranchNews, LinkedBy, News};
use stead_daemon::database::open_items::{self, TerminalPlacement};
use stead_daemon::database::stead_messages as db_stead_messages;
use stead_daemon::database::terminals::TerminalCommand;
use stead_daemon::database::{
    WriteTx, checkpoints as db_checkpoints, environment_index, harness_sessions, holders, outbox,
    terminals as db_terminals, thread_log, thread_queue, threads as db_threads,
    usage_limit_resumes, worktrees as db_worktrees,
};
use stead_daemon::forge::{Item, LinkKind, PullRequest, Reference, Repository};
use stead_daemon::profile::Profiles;
use stead_daemon::serve::{Options, RunningSteady};
use stead_daemon::session::{Requests, SteadyRequests};
use stead_daemon::terminals::{SpawnTerminal, SpawnWorktreeSetup};
use stead_daemon::threads::lifecycle::{self, DeletedThread};
use stead_daemon::threads::stead_messages::{self, SteadMessage};
use stead_protocol::Timestamp;
use stead_protocol::environment_index::IndexChange;
use stead_protocol::git_status::PullRequestState;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{
    ErrorCode, Outcome, RequestBody, RequestError, ResponseBody, RewindMode,
};
use stead_protocol::server::Principal;
use stead_protocol::stream::SubscriptionId;
use stead_protocol::terminal::{
    NewTabPosition, TERMINAL_RECORD_KIND, TerminalId, TerminalKind, TerminalOnExit, TerminalOpen,
    TerminalOpenPlacement,
};
use stead_protocol::thread::{
    BackgroundWork, BackgroundWorkId, BackgroundWorkKind, BackgroundWorkReport, THREAD_RECORD_KIND,
    Thread, ThreadParent, ThreadState, WorkspaceStrategy,
};
use stead_protocol::thread_log::{
    ItemId, ItemKind, SteadReason, SteadReasonKind, ThreadId, TurnId,
};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const REPO_NAME: &str = "soodoh/stead";

type InternalCall = Box<dyn FnOnce(&mut WriteTx<'_>, &Profiles, Timestamp) + Send>;

/// Delegates to [`SteadyRequests`] and lets tests run an internal call with Steady's real
/// `Profiles` inside a write transaction via `RequestBody::TestIncrement`.
#[derive(Clone, Default)]
struct Internal {
    next: Arc<Mutex<Option<InternalCall>>>,
}

impl Requests for Internal {
    fn check(
        &self,
        body: &RequestBody,
        profiles: &Profiles,
        project_path: Option<&str>,
    ) -> Option<RequestError> {
        SteadyRequests.check(body, profiles, project_path)
    }

    fn apply(
        &self,
        tx: &mut WriteTx<'_>,
        principal: Principal,
        body: RequestBody,
        profiles: &Profiles,
        repo: Option<&str>,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        if body == RequestBody::TestIncrement {
            let call = self.next.lock().unwrap().take().unwrap();
            call(tx, profiles, now);
            return Ok(Outcome::Result(ResponseBody::TestIncremented { count: 0 }));
        }
        SteadyRequests.apply(tx, principal, body, profiles, repo, now)
    }

    fn answer(
        &self,
        connection: &Connection,
        principal: Principal,
        body: RequestBody,
    ) -> rusqlite::Result<Outcome> {
        SteadyRequests.answer(connection, principal, body)
    }
}

impl Internal {
    fn options(&self, home: &Home) -> Options {
        Options {
            requests: Arc::new(self.clone()),
            archive_tick: Duration::from_millis(50),
            ..home.options()
        }
    }

    fn call<T: Send + 'static>(
        &self,
        client: &Client,
        call: impl FnOnce(&mut WriteTx<'_>, &Profiles, Timestamp) -> rusqlite::Result<T>
        + Send
        + 'static,
    ) -> T {
        let result = Arc::new(Mutex::new(None));
        let returned = Arc::clone(&result);
        *self.next.lock().unwrap() = Some(Box::new(move |tx, profiles, now| {
            *returned.lock().unwrap() = Some(call(tx, profiles, now).unwrap());
        }));
        assert_eq!(
            ok(client, RequestBody::TestIncrement),
            ResponseBody::TestIncremented { count: 0 }
        );
        result.lock().unwrap().take().unwrap()
    }
}

fn base_options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        archive_tick: Duration::from_millis(50),
        ..home.options()
    }
}

fn recording_options(home: &Home) -> (Options, Arc<Mutex<Vec<DeletedThread>>>) {
    let deleted = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&deleted);
    let options = Options {
        requests: Arc::new(SteadyRequests),
        archive_tick: Duration::from_millis(50),
        on_thread_deleted: Arc::new(move |event| {
            sink.lock().unwrap().push(event);
        }),
        ..home.options()
    };
    (options, deleted)
}

fn init_git_repo(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    run_git(dir, &["init", "-q", "-b", "main"]);
    run_git(dir, &["config", "user.email", "test@stead.local"]);
    run_git(dir, &["config", "user.name", "Stead Test"]);
    fs::write(dir.join("README.md"), "hello\n").unwrap();
    run_git(dir, &["add", "README.md"]);
    run_git(dir, &["commit", "-q", "-m", "initial"]);
    dir.canonicalize().unwrap()
}

fn run_git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

fn ok(client: &Client, body: RequestBody) -> ResponseBody {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Result(result) => result,
        Outcome::Error(error) => panic!("expected Ok, got {error:?}"),
    }
}

fn err_code(client: &Client, body: RequestBody) -> ErrorCode {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Error(error) => error.code,
        Outcome::Result(result) => panic!("expected Err, got {result:?}"),
    }
}

fn add_project(client: &Client, repo: &Path) -> ProjectId {
    match ok(
        client,
        RequestBody::ProjectAdd {
            path: repo.to_string_lossy().into_owned(),
            title: None,
        },
    ) {
        ResponseBody::ProjectAdded { project } => project.id,
        other => panic!("unexpected response: {other:?}"),
    }
}

fn create_thread(client: &Client, cwd: &Path, workspace: Option<WorkspaceStrategy>) -> Thread {
    match ok(
        client,
        RequestBody::ThreadCreate {
            cwd: cwd.to_string_lossy().into_owned(),
            title: None,
            options: None,
            workspace: workspace.map(Box::new),
        },
    ) {
        ResponseBody::ThreadCreated { thread } => *thread,
        other => panic!("unexpected response: {other:?}"),
    }
}

fn thread_record(
    client: &Client,
    index_sub: SubscriptionId,
    thread_id: &ThreadId,
) -> Option<Value> {
    client
        .environment_index(index_sub)
        .and_then(|(_, records)| records.get(THREAD_RECORD_KIND, thread_id.as_str()).cloned())
}

fn wait_for_thread_record(
    client: &Client,
    index_sub: SubscriptionId,
    thread_id: &ThreadId,
    what: &str,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + PATIENCE;
    let mut last = None;
    loop {
        while client.events().try_recv().is_ok() {}
        if let Some(record) = thread_record(client, index_sub, thread_id) {
            if predicate(&record) {
                return record;
            }
            last = Some(record);
        }
        assert!(
            Instant::now() < deadline,
            "{what} never happened (last = {last:#?})"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_thread_deleted(client: &Client, index_sub: SubscriptionId, thread_id: &ThreadId) {
    wait_for("thread index record deleted", || {
        while client.events().try_recv().is_ok() {}
        let (_, records) = client.environment_index(index_sub)?;
        records
            .get(THREAD_RECORD_KIND, thread_id.as_str())
            .is_none()
            .then_some(())
    });
}

fn install_idle_claude(home: &Home) {
    home.install(
        r#"while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
    case "$line" in
        *'"subtype":"initialize"'*)
            printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"claude_code_version":"2.1.348","current_permission_mode":"bypassPermissions","capabilities":["stop_task","background_tasks"],"commands":[],"models":[]}}}\n' "$id";;
        *'"subtype":"get_settings"'*)
            printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"applied":{"model":"claude-haiku-5-5","effort":"high"}}}}\n' "$id";;
        *'"type":"control_request"'*)
            printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$id";;
    esac
done"#,
    );
}

fn install_bg_and_title_claude(home: &Home, clear_bg_flag: &Path) {
    let script = format!(
        r#"while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
    case "$line" in
        *'"subtype":"initialize"'*)
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"claude_code_version":"2.1.348","current_permission_mode":"bypassPermissions","capabilities":["stop_task","background_tasks"],"commands":[],"models":[]}}}}}}\n' "$id";;
        *'"subtype":"get_settings"'*)
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"applied":{{"model":"claude-haiku-5-5","effort":"high"}}}}}}}}\n' "$id";;
        *'"type":"control_request"'*)
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{}}}}}}\n' "$id";;
        *'"Start bg"'*)
            uuid=$(printf '%s' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
            printf '{{"type":"system","subtype":"init","session_id":"s-bg","claude_code_version":"2.1.348","user_message_uuids":["%s"]}}\n' "$uuid"
            printf '{{"type":"user","uuid":"%s","isReplay":true,"session_id":"s-bg","message":{{"role":"user","content":[{{"type":"text","text":"Start bg"}}]}}}}\n' "$uuid"
            printf '{{"type":"system","subtype":"background_tasks_changed","tasks":[{{"task_id":"bg-1","task_type":"local_bash","description":"long task"}}]}}\n'
            printf '{{"type":"assistant","uuid":"a1","session_id":"s-bg","message":{{"id":"m1","role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"Started"}}],"stop_reason":"end_turn"}}}}\n'
            printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"s-bg","result":"Started"}}\n'
            (
                while [ ! -f "{flag}" ]; do sleep 0.02; done
                printf '{{"type":"system","subtype":"background_tasks_changed","tasks":[]}}\n'
            ) &
            ;;
        *'"Rename test"'*)
            uuid=$(printf '%s' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
            printf '{{"type":"system","subtype":"init","session_id":"s-title","claude_code_version":"2.1.348","user_message_uuids":["%s"]}}\n' "$uuid"
            printf '{{"type":"user","uuid":"%s","isReplay":true,"session_id":"s-title","message":{{"role":"user","content":[{{"type":"text","text":"Rename test"}}]}}}}\n' "$uuid"
            printf '{{"type":"system","subtype":"custom_title","customTitle":"Harness title","session_id":"s-title"}}\n'
            printf '{{"type":"assistant","uuid":"a2","session_id":"s-title","message":{{"id":"m2","role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"Done"}}],"stop_reason":"end_turn"}}}}\n'
            printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"s-title","result":"Done"}}\n'
            ;;
        *'"Finish turn"'*)
            uuid=$(printf '%s' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
            printf '{{"type":"system","subtype":"init","session_id":"s-fin","claude_code_version":"2.1.348","user_message_uuids":["%s"]}}\n' "$uuid"
            printf '{{"type":"user","uuid":"%s","isReplay":true,"session_id":"s-fin","message":{{"role":"user","content":[{{"type":"text","text":"Finish turn"}}]}}}}\n' "$uuid"
            printf '{{"type":"assistant","uuid":"a3","session_id":"s-fin","message":{{"id":"m3","role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"Finished"}}],"stop_reason":"end_turn"}}}}\n'
            printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"s-fin","result":"Finished"}}\n'
            ;;
    esac
done"#,
        flag = clear_bg_flag.display()
    );
    home.install(&script);
}

fn open_shell_terminal(
    client: &Client,
    project_id: &ProjectId,
    thread_id: &ThreadId,
    ephemeral: bool,
    command: Option<String>,
) -> TerminalId {
    let open = TerminalOpen {
        project_id: Some(project_id.clone()),
        thread_id: Some(thread_id.clone()),
        command,
        cwd: None,
        on_exit: if ephemeral {
            TerminalOnExit::Close
        } else {
            TerminalOnExit::Keep
        },
        ephemeral,
        input_file: None,
        placement: (!ephemeral).then_some(TerminalOpenPlacement::ConversationPane),
    };
    match ok(client, RequestBody::TerminalOpen(Box::new(open))) {
        ResponseBody::TerminalOpened { terminal_id } => terminal_id,
        other => panic!("unexpected response: {other:?}"),
    }
}

fn owned_pr_ref(number: u64) -> Reference {
    Reference {
        repository: Repository::from_remote(&format!("github.com/{REPO_NAME}")).unwrap(),
        kind: LinkKind::PullRequest,
        number,
    }
}

fn pr_item(number: u64, state: PullRequestState, closed_at: Option<Timestamp>) -> Item {
    Item::PullRequest(PullRequest {
        url: format!("https://github.com/{REPO_NAME}/pull/{number}"),
        number,
        title: format!("PR #{number}"),
        state,
        closed_at,
        head_branch: None,
        head_sha: None,
        readiness: None,
    })
}

fn record_pr_link(
    steady: &RunningSteady,
    thread_id: &ThreadId,
    number: u64,
    state: PullRequestState,
    closed_at: Option<Timestamp>,
    archives_on_close: bool,
    now: Timestamp,
) {
    let tid = thread_id.clone();
    steady
        .database()
        .write(move |tx| {
            let reference = owned_pr_ref(number);
            links::link(tx, &tid, &reference, LinkedBy::Owner, now)?;
            links::record(
                tx,
                &tid,
                News {
                    branch: Option::<BranchNews>::None,
                    items: vec![(reference, pr_item(number, state, closed_at))],
                },
                archives_on_close,
                now,
            )
        })
        .unwrap();
}

fn set_working_and_owner_activity(steady: &RunningSteady, thread_id: &ThreadId, now: Timestamp) {
    let tid = thread_id.clone();
    steady
        .database()
        .write(move |tx| {
            db_threads::set_state(tx, &tid, ThreadState::Working)?;
            db_threads::touch_activity(tx, &tid, now)?;
            Ok(())
        })
        .unwrap();
}

fn make_delegated_child(
    internal: &Internal,
    client: &Client,
    parent_id: &ThreadId,
    cwd: &Path,
    state: ThreadState,
) -> ThreadId {
    let pid = parent_id.clone();
    let cwd_str = cwd.to_string_lossy().into_owned();
    internal.call(client, move |tx, profiles, now| {
        let cid = ThreadId::new(stead_daemon::random::ulid(now).unwrap().to_string());
        let thread = Thread {
            id: cid.clone(),
            project_id: None,
            cwd: cwd_str,
            title: Some("Child task".to_owned()),
            state,
            profile: "claude".to_owned(),
            model: None,
            effort: None,
            model_options: Default::default(),
            access_level: stead_protocol::thread::AccessLevel::FullAccess,
            plan_mode: false,
            parent: Some(Box::new(ThreadParent::Delegated { thread_id: pid })),
        };
        db_threads::create(tx, &thread, now)?;
        db_threads::touch_activity(tx, &cid, now)?;
        harness_sessions::create_first(tx, &cid)?;
        db_threads::set_state(tx, &cid, state)?;
        stead_daemon::threads::index::publish(tx, &cid, profiles, now)?;
        Ok(cid)
    })
}

#[test]
fn pin_archive_unarchive_transitions_unknown_thread_and_owner_message_reactivation() {
    let home = Home::new();
    install_idle_claude(&home);
    let _steady = home.start(base_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let thread = create_thread(&client, home.root(), None);

    // Unknown thread is refused on every lifecycle request.
    let missing = ThreadId::new("01MISSING00000000000000001");
    for req in [
        RequestBody::ThreadPin {
            thread_id: missing.clone(),
        },
        RequestBody::ThreadUnpin {
            thread_id: missing.clone(),
        },
        RequestBody::ThreadArchive {
            thread_id: missing.clone(),
        },
        RequestBody::ThreadUnarchive {
            thread_id: missing.clone(),
        },
        RequestBody::ThreadDelete {
            thread_id: missing.clone(),
            remove_worktree: false,
        },
        RequestBody::ThreadSetDraft {
            thread_id: missing.clone(),
            text: Some("hi".to_owned()),
            attachments: None,
        },
        RequestBody::ThreadRename {
            thread_id: missing,
            title: Some("Title".to_owned()),
        },
    ] {
        assert_eq!(err_code(&client, req), ErrorCode::UnknownThread);
    }

    // Pin active thread.
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadPin {
                thread_id: thread.id.clone(),
            }
        ),
        ResponseBody::ThreadPinned
    );
    wait_for_thread_record(&client, index, &thread.id, "pinned", |r| {
        r["pinned"] == true && r["archived"] == false
    });

    // Archiving a pinned Thread unpins it.
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadArchive {
                thread_id: thread.id.clone(),
            }
        ),
        ResponseBody::ThreadArchived
    );
    wait_for_thread_record(&client, index, &thread.id, "archived unpins", |r| {
        r["pinned"] == false && r["archived"] == true
    });

    // Pinning an archived Thread makes it active again.
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadPin {
                thread_id: thread.id.clone(),
            }
        ),
        ResponseBody::ThreadPinned
    );
    wait_for_thread_record(&client, index, &thread.id, "pin reactivates", |r| {
        r["pinned"] == true && r["archived"] == false
    });

    // Unpin, archive, then unarchive explicitly.
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadUnpin {
                thread_id: thread.id.clone(),
            }
        ),
        ResponseBody::ThreadUnpinned
    );
    wait_for_thread_record(&client, index, &thread.id, "unpinned", |r| {
        r["pinned"] == false && r["archived"] == false
    });
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadArchive {
                thread_id: thread.id.clone(),
            }
        ),
        ResponseBody::ThreadArchived
    );
    wait_for_thread_record(&client, index, &thread.id, "archived", |r| {
        r["archived"] == true
    });
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadUnarchive {
                thread_id: thread.id.clone(),
            }
        ),
        ResponseBody::ThreadUnarchived
    );
    wait_for_thread_record(&client, index, &thread.id, "unarchived", |r| {
        r["archived"] == false
    });

    // Sending a new owner message to an archived Thread reactivates it.
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadArchive {
                thread_id: thread.id.clone(),
            }
        ),
        ResponseBody::ThreadArchived
    );
    wait_for_thread_record(&client, index, &thread.id, "archived before send", |r| {
        r["archived"] == true
    });
    assert!(matches!(
        ok(
            &client,
            RequestBody::ThreadSend {
                thread_id: thread.id.clone(),
                text: "Wake back up".to_owned(),
                follow_up: None,
                attachments: Vec::new(),
            }
        ),
        ResponseBody::ThreadSent { .. }
    ));
    wait_for_thread_record(&client, index, &thread.id, "send reactivates", |r| {
        r["archived"] == false && r["empty"] == false
    });
}

#[test]
fn manual_archive_ends_terminals_stops_background_work_and_delegated_and_drops_stead_messages() {
    let home = Home::new();
    let repo = init_git_repo(&home.root().join("repo"));
    let clear_bg = home.root().join("clear-bg");
    install_bg_and_title_claude(&home, &clear_bg);
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let project_id = add_project(&client, &repo);
    let thread = create_thread(&client, &repo, None);

    // Open both a non-ephemeral shell Terminal and an ephemeral popup Terminal on the Thread.
    let shell_term = open_shell_terminal(&client, &project_id, &thread.id, false, None);
    let popup_term = open_shell_terminal(
        &client,
        &project_id,
        &thread.id,
        true,
        Some("sleep 60".to_owned()),
    );

    // Start a Background work entry and let Turn 1 complete back to Idle.
    ok(
        &client,
        RequestBody::ThreadSend {
            thread_id: thread.id.clone(),
            text: "Start bg".to_owned(),
            follow_up: None,
            attachments: Vec::new(),
        },
    );
    wait_for_thread_record(&client, index, &thread.id, "bg reported", |r| {
        r["state"] == "idle"
            && r["background_work"]["entries"]
                .as_array()
                .is_some_and(|e| e.len() == 1)
    });

    // Queue a waiting Stead message (put directly in `stead_messages` as waiting) and create an
    // unfinished Delegated child thread with a queued Stead message and Working state.
    let tid = thread.id.clone();
    steady
        .database()
        .write(move |tx| {
            db_stead_messages::add(
                tx,
                &tid,
                &SteadMessage {
                    reasons: vec![SteadReason {
                        kind: SteadReasonKind::InterruptedTurn,
                        threads: Vec::new(),
                    }],
                    text: "Should be dropped on archive".to_owned(),
                },
            )?;
            Ok(())
        })
        .unwrap();
    let child_id =
        make_delegated_child(&internal, &client, &thread.id, &repo, ThreadState::Working);
    let cid_for_mark = child_id.clone();
    steady
        .database()
        .write(move |tx| {
            let mut mapping = harness_sessions::mapping(tx, &cid_for_mark)?;
            mapping.user_message_accepted(
                stead_harness::CommandId::new("cmd-child"),
                ItemId::new("item-child"),
            );
            harness_sessions::set_mapping(tx, &cid_for_mark, &mapping)
        })
        .unwrap();

    // Archive by hand.
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadArchive {
                thread_id: thread.id.clone(),
            }
        ),
        ResponseBody::ThreadArchived
    );

    // Parent is archived, Background work is cleared once process ends, both Terminals are gone,
    // waiting Stead message is dropped, and the Delegated child was stopped.
    wait_for_thread_record(
        &client,
        index,
        &thread.id,
        "parent archived and bg cleared",
        |r| {
            r["archived"] == true
                && r["background_work"]["entries"]
                    .as_array()
                    .is_some_and(Vec::is_empty)
        },
    );
    wait_for("both terminals removed from index", || {
        while client.events().try_recv().is_ok() {}
        let (_, records) = client.environment_index(index)?;
        (records
            .get(TERMINAL_RECORD_KIND, shell_term.as_str())
            .is_none()
            && records
                .get(TERMINAL_RECORD_KIND, popup_term.as_str())
                .is_none())
        .then_some(())
    });
    assert_eq!(
        steady
            .database()
            .read(|c| db_terminals::get(c, &shell_term))
            .unwrap(),
        None
    );
    assert!(
        steady
            .database()
            .read(|c| db_stead_messages::waiting(c, &thread.id))
            .unwrap()
            .iter()
            .all(|message| message.text.contains("long task")),
        "only the note on what the archive stopped may wait"
    );
    wait_for("delegated child stopped", || {
        let mapping = steady
            .database()
            .read(|c| harness_sessions::mapping(c, &child_id))
            .unwrap();
        (!mapping.is_working()).then_some(())
    });
}

#[test]
fn auto_archive_inactivity_respects_pin_waiting_on_user_project_override_and_stead_messages() {
    let home = Home::new();
    let repo_5d = init_git_repo(&home.root().join("repo-5d"));
    let repo_off = init_git_repo(&home.root().join("repo-off"));
    home.configure(&format!(
        "[archive]\nafter_days = 2\n\n[projects.\"{}\".archive]\nafter_days = 5\n\n[projects.\"{}\".archive]\nafter_days = 0\n",
        repo_5d.display(),
        repo_off.display(),
    ));
    install_idle_claude(&home);
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    add_project(&client, &repo_5d);
    add_project(&client, &repo_off);

    let normal = create_thread(&client, home.root(), None);
    let pinned = create_thread(&client, home.root(), None);
    let waiting = create_thread(&client, home.root(), None);
    let override_5d = create_thread(&client, &repo_5d, None);
    let disabled = create_thread(&client, &repo_off, None);

    ok(
        &client,
        RequestBody::ThreadPin {
            thread_id: pinned.id.clone(),
        },
    );
    let wid = waiting.id.clone();
    steady
        .database()
        .write(move |tx| db_threads::set_state(tx, &wid, ThreadState::WaitingOnUser))
        .unwrap();

    // Advance 1 day and send a message from Stead on `normal`: must NOT restart the timer.
    home.advance_clock(DAY);
    let nid = normal.id.clone();
    internal.call(&client, move |tx, profiles, now| {
        stead_messages::queue(
            tx,
            &nid,
            SteadMessage {
                reasons: vec![SteadReason {
                    kind: SteadReasonKind::InterruptedTurn,
                    threads: Vec::new(),
                }],
                text: "Automatic note".to_owned(),
            },
            profiles,
            now,
        )?;
        // Simulate the Stead message Turn finishing without owner activity.
        let empty_map = stead_daemon::mapper::MappingState::new(0);
        harness_sessions::set_mapping(tx, &nid, &empty_map)?;
        db_threads::set_state(tx, &nid, ThreadState::Idle)
    });
    // Still before 2 days: none archived.
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &normal.id))
            .unwrap()
    );

    // Advance to 2 days total: `normal` archives (Stead message did NOT reset timer); others stay.
    home.advance_clock(DAY);
    wait_for_thread_record(&client, index, &normal.id, "normal archived at 2d", |r| {
        r["archived"] == true
    });
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &override_5d.id))
            .unwrap()
    );
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &pinned.id))
            .unwrap()
    );
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &waiting.id))
            .unwrap()
    );
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &disabled.id))
            .unwrap()
    );

    // Advance to 5 days total: `override_5d` archives; pinned, waiting, and disabled stay active.
    home.advance_clock(3 * DAY);
    wait_for_thread_record(
        &client,
        index,
        &override_5d.id,
        "override_5d archived at 5d",
        |r| r["archived"] == true,
    );

    // Advance to 10 days total: pinned, waiting_on_user, and after_days = 0 remain active.
    home.advance_clock(5 * DAY);
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &pinned.id))
            .unwrap()
    );
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &waiting.id))
            .unwrap()
    );
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &disabled.id))
            .unwrap()
    );
}

#[test]
fn auto_archive_defers_on_foreground_terminal_and_ignores_ephemeral_terminal() {
    let home = Home::new();
    let repo = init_git_repo(&home.root().join("repo"));
    home.configure("[archive]\nafter_days = 1\n");
    let steady = home.start(base_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let project_id = add_project(&client, &repo);

    let with_fg = create_thread(&client, &repo, None);
    let with_ephemeral = create_thread(&client, &repo, None);

    let release = home.root().join("release-fg");
    let waiter = format!(
        "while [ ! -f \"{}\" ]; do sleep 0.05; done",
        release.display()
    );
    let fg_term = open_shell_terminal(
        &client,
        &project_id,
        &with_fg.id,
        false,
        Some(waiter.clone()),
    );
    let eph_term =
        open_shell_terminal(&client, &project_id, &with_ephemeral.id, true, Some(waiter));

    // Wait until the non-ephemeral command Terminal is reported Running.
    wait_for("non-ephemeral terminal running", || {
        steady
            .database()
            .read(|c| db_terminals::thread_has_running_program(c, &with_fg.id))
            .unwrap()
            .then_some(())
    });

    // Advance past after_days: ephemeral-only Thread archives immediately; foreground-Terminal
    // Thread waits rather than skipping permanently.
    home.advance_clock(DAY);
    wait_for_thread_record(
        &client,
        index,
        &with_ephemeral.id,
        "ephemeral thread archived",
        |r| r["archived"] == true,
    );
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &with_fg.id))
            .unwrap()
    );

    // End the foreground program: deferred auto-archive now runs once!
    fs::write(&release, b"go").unwrap();
    wait_for_thread_record(
        &client,
        index,
        &with_fg.id,
        "foreground thread archived after exit",
        |r| r["archived"] == true,
    );
    wait_for("foreground terminal deleted on archive", || {
        while client.events().try_recv().is_ok() {}
        let (_, records) = client.environment_index(index)?;
        (records
            .get(TERMINAL_RECORD_KIND, fg_term.as_str())
            .is_none()
            && records
                .get(TERMINAL_RECORD_KIND, eph_term.as_str())
                .is_none())
        .then_some(())
    });
}

#[test]
fn auto_archive_defers_on_background_work_and_not_reported_counts_as_none() {
    let home = Home::new();
    let clear_bg = home.root().join("clear-bg");
    home.configure("[archive]\nafter_days = 1\n");
    install_bg_and_title_claude(&home, &clear_bg);
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();

    let with_bg = create_thread(&client, home.root(), None);
    let not_reported = create_thread(&client, home.root(), None);

    // Put `with_bg` into Reported background work via the real fake Harness.
    ok(
        &client,
        RequestBody::ThreadSend {
            thread_id: with_bg.id.clone(),
            text: "Start bg".to_owned(),
            follow_up: None,
            attachments: Vec::new(),
        },
    );
    wait_for_thread_record(&client, index, &with_bg.id, "bg active", |r| {
        r["state"] == "idle"
            && r["background_work"]["entries"]
                .as_array()
                .is_some_and(|e| !e.is_empty())
    });

    // Confirm `not_reported` truly has `NotReported`.
    let nr_id = not_reported.id.clone();
    assert_eq!(
        steady
            .database()
            .read(move |c| Ok(harness_sessions::mapping(c, &nr_id)?
                .background_work()
                .clone()))
            .unwrap(),
        BackgroundWorkReport::NotReported
    );

    // Advance past after_days: `not_reported` archives; `with_bg` waits.
    home.advance_clock(DAY);
    wait_for_thread_record(
        &client,
        index,
        &not_reported.id,
        "not_reported archived",
        |r| r["archived"] == true,
    );
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &with_bg.id))
            .unwrap()
    );

    // Sanity check the reported shape too, then release bg-1 -> `with_bg` archives once!
    let expected = BackgroundWork {
        id: BackgroundWorkId::new("bg-1"),
        kind: BackgroundWorkKind::Command,
        description: "long task".to_owned(),
        started_at: None,
    };
    let wbid = with_bg.id.clone();
    assert_eq!(
        steady
            .database()
            .read(move |c| Ok(harness_sessions::mapping(c, &wbid)?
                .background_work()
                .clone()))
            .unwrap(),
        BackgroundWorkReport::Reported {
            entries: vec![expected],
        }
    );
    fs::write(&clear_bg, b"done").unwrap();
    wait_for_thread_record(
        &client,
        index,
        &with_bg.id,
        "with_bg archived once bg finished",
        |r| r["archived"] == true,
    );
}

#[test]
fn auto_archive_defers_on_unfinished_delegated_thread_and_delete_stops_it() {
    let home = Home::new();
    home.configure("[archive]\nafter_days = 1\n");
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();

    let parent = create_thread(&client, home.root(), None);
    let child = make_delegated_child(
        &internal,
        &client,
        &parent.id,
        home.root(),
        ThreadState::Working,
    );

    // Advance past after_days: parent waits while Delegated child is Working.
    home.advance_clock(DAY);
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &parent.id))
            .unwrap()
    );

    // Child finishes -> parent archives once!
    let cid = child.clone();
    steady
        .database()
        .write(move |tx| db_threads::set_state(tx, &cid, ThreadState::Idle))
        .unwrap();
    wait_for_thread_record(
        &client,
        index,
        &parent.id,
        "parent archived once child idle",
        |r| r["archived"] == true,
    );

    // Deleting a parent stops its unfinished Delegated child.
    let parent2 = create_thread(&client, home.root(), None);
    let child2 = make_delegated_child(
        &internal,
        &client,
        &parent2.id,
        home.root(),
        ThreadState::Working,
    );
    let cid2 = child2.clone();
    steady
        .database()
        .write(move |tx| {
            let mut mapping = harness_sessions::mapping(tx, &cid2)?;
            mapping.user_message_accepted(
                stead_harness::CommandId::new("cmd-del"),
                ItemId::new("item-del"),
            );
            harness_sessions::set_mapping(tx, &cid2, &mapping)
        })
        .unwrap();
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadDelete {
                thread_id: parent2.id.clone(),
                remove_worktree: false,
            }
        ),
        ResponseBody::ThreadDeleted
    );
    wait_for_thread_deleted(&client, index, &parent2.id);
    wait_for("child stopped after parent delete", || {
        let mapping = steady
            .database()
            .read(|c| harness_sessions::mapping(c, &child2))
            .unwrap();
        (!mapping.is_working()).then_some(())
    });
}

#[test]
fn pr_close_archive_follows_last_open_owned_pr_waits_across_restart_checks_setting_and_never_repeats()
 {
    let home = Home::new();
    let repo = init_git_repo(&home.root().join("repo"));
    let steady = home.start(base_options(&home));
    let (client, _) = home.connect();
    let _index = client.subscribe_environment_index();
    add_project(&client, &repo);
    let thread = create_thread(&client, &repo, None);

    // Two open owned PRs: merging the first must NOT archive.
    let t0 = home.now();
    record_pr_link(
        &steady,
        &thread.id,
        1,
        PullRequestState::Open,
        None,
        true,
        t0,
    );
    record_pr_link(
        &steady,
        &thread.id,
        2,
        PullRequestState::Open,
        None,
        true,
        t0,
    );
    home.advance_clock(Duration::from_secs(10));
    record_pr_link(
        &steady,
        &thread.id,
        1,
        PullRequestState::Merged,
        Some(home.now()),
        true,
        home.now(),
    );
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &thread.id))
            .unwrap()
    );

    // Mark Working, then merge PR #2 (last open owned PR): must wait.
    set_working_and_owner_activity(&steady, &thread.id, home.now());
    home.advance_clock(Duration::from_secs(10));
    record_pr_link(
        &steady,
        &thread.id,
        2,
        PullRequestState::Merged,
        Some(home.now()),
        true,
        home.now(),
    );
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &thread.id))
            .unwrap()
    );

    // Restart Steady while still Working: pending PR archive survives restart!
    drop(client);
    drop(steady);
    let steady = home.start(base_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &thread.id))
            .unwrap()
    );

    // Turn finishes (no longer Working) -> archives once!
    let tid = thread.id.clone();
    steady
        .database()
        .write(move |tx| db_threads::set_state(tx, &tid, ThreadState::Idle))
        .unwrap();
    wait_for_thread_record(&client, index, &thread.id, "archived on PR #2 merge", |r| {
        r["archived"] == true
    });

    // Unarchive -> the same merge never archives it again!
    ok(
        &client,
        RequestBody::ThreadUnarchive {
            thread_id: thread.id.clone(),
        },
    );
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &thread.id))
            .unwrap()
    );

    // Turning `archive.on_pr_close = false` while a PR archive is pending prevents archiving when
    // the Thread becomes Idle.
    let thread2 = create_thread(&client, &repo, None);
    let t1 = home.now();
    record_pr_link(
        &steady,
        &thread2.id,
        3,
        PullRequestState::Open,
        None,
        true,
        t1,
    );
    set_working_and_owner_activity(&steady, &thread2.id, t1);
    home.advance_clock(Duration::from_secs(10));
    record_pr_link(
        &steady,
        &thread2.id,
        3,
        PullRequestState::Merged,
        Some(home.now()),
        true,
        home.now(),
    );
    let revision = match ok(&client, RequestBody::SettingsText) {
        ResponseBody::SettingsText { revision, .. } => revision,
        other => panic!("unexpected response: {other:?}"),
    };
    assert!(matches!(
        ok(
            &client,
            RequestBody::SettingsReplace {
                base: revision,
                text: "[archive]\non_pr_close = false\n".to_owned(),
            },
        ),
        ResponseBody::SettingsWritten { .. }
    ));
    let tid2 = thread2.id.clone();
    steady
        .database()
        .write(move |tx| db_threads::set_state(tx, &tid2, ThreadState::Idle))
        .unwrap();
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &thread2.id))
            .unwrap()
    );
}

#[test]
fn pr_close_archive_cancelled_by_owner_message_even_before_poll_and_by_pin_but_not_stead_message() {
    let home = Home::new();
    install_idle_claude(&home);
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();

    // Case A: PR merges while `waiting_on_user`; a message from Stead does NOT cancel it.
    let thread_stead = create_thread(&client, home.root(), None);
    let t0 = home.now();
    record_pr_link(
        &steady,
        &thread_stead.id,
        10,
        PullRequestState::Open,
        None,
        true,
        t0,
    );
    let tsid = thread_stead.id.clone();
    steady
        .database()
        .write(move |tx| db_threads::set_state(tx, &tsid, ThreadState::WaitingOnUser))
        .unwrap();
    home.advance_clock(Duration::from_secs(10));
    record_pr_link(
        &steady,
        &thread_stead.id,
        10,
        PullRequestState::Merged,
        Some(home.now()),
        true,
        home.now(),
    );
    let tsid = thread_stead.id.clone();
    internal.call(&client, move |tx, profiles, now| {
        stead_messages::queue(
            tx,
            &tsid,
            SteadMessage {
                reasons: vec![SteadReason {
                    kind: SteadReasonKind::InterruptedTurn,
                    threads: Vec::new(),
                }],
                text: "From Stead".to_owned(),
            },
            profiles,
            now,
        )?;
        // Simulate the Stead-started Turn finishing without owner activity.
        harness_sessions::set_mapping(tx, &tsid, &stead_daemon::mapper::MappingState::new(0))?;
        db_threads::set_state(tx, &tsid, ThreadState::Idle)
    });
    wait_for_thread_record(
        &client,
        index,
        &thread_stead.id,
        "stead msg did not cancel",
        |r| r["archived"] == true,
    );

    // Case B: PR merges while `waiting_on_user`; owner message cancels it!
    let thread_msg = create_thread(&client, home.root(), None);
    record_pr_link(
        &steady,
        &thread_msg.id,
        11,
        PullRequestState::Open,
        None,
        true,
        home.now(),
    );
    let tmid = thread_msg.id.clone();
    steady
        .database()
        .write(move |tx| db_threads::set_state(tx, &tmid, ThreadState::WaitingOnUser))
        .unwrap();
    home.advance_clock(Duration::from_secs(10));
    record_pr_link(
        &steady,
        &thread_msg.id,
        11,
        PullRequestState::Merged,
        Some(home.now()),
        true,
        home.now(),
    );
    home.advance_clock(Duration::from_secs(10));
    ok(
        &client,
        RequestBody::ThreadSend {
            thread_id: thread_msg.id.clone(),
            text: "Follow up after merge".to_owned(),
            follow_up: None,
            attachments: Vec::new(),
        },
    );
    let tmid = thread_msg.id.clone();
    steady
        .database()
        .write(move |tx| {
            harness_sessions::set_mapping(tx, &tmid, &stead_daemon::mapper::MappingState::new(0))?;
            db_threads::set_state(tx, &tmid, ThreadState::Idle)
        })
        .unwrap();
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &thread_msg.id))
            .unwrap()
    );

    // Case C: PR merges at `merge_at`, owner sends message at `merge_at + 10s` BEFORE Steady
    // learns of the merge at `merge_at + 20s` -> must NOT archive!
    let thread_race = create_thread(&client, home.root(), None);
    record_pr_link(
        &steady,
        &thread_race.id,
        12,
        PullRequestState::Open,
        None,
        true,
        home.now(),
    );
    home.advance_clock(Duration::from_secs(10));
    let merge_at = home.now();
    home.advance_clock(Duration::from_secs(10));
    ok(
        &client,
        RequestBody::ThreadSend {
            thread_id: thread_race.id.clone(),
            text: "Message after merge before poll".to_owned(),
            follow_up: None,
            attachments: Vec::new(),
        },
    );
    let trid = thread_race.id.clone();
    steady
        .database()
        .write(move |tx| {
            harness_sessions::set_mapping(tx, &trid, &stead_daemon::mapper::MappingState::new(0))?;
            db_threads::set_state(tx, &trid, ThreadState::Idle)
        })
        .unwrap();
    home.advance_clock(Duration::from_secs(10));
    record_pr_link(
        &steady,
        &thread_race.id,
        12,
        PullRequestState::Merged,
        Some(merge_at),
        true,
        home.now(),
    );
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &thread_race.id))
            .unwrap()
    );

    // Case D: PR merges while `waiting_on_user`; Pin then Unpin cancels it!
    let thread_pin = create_thread(&client, home.root(), None);
    record_pr_link(
        &steady,
        &thread_pin.id,
        13,
        PullRequestState::Open,
        None,
        true,
        home.now(),
    );
    let tpid = thread_pin.id.clone();
    steady
        .database()
        .write(move |tx| db_threads::set_state(tx, &tpid, ThreadState::WaitingOnUser))
        .unwrap();
    home.advance_clock(Duration::from_secs(10));
    record_pr_link(
        &steady,
        &thread_pin.id,
        13,
        PullRequestState::Merged,
        Some(home.now()),
        true,
        home.now(),
    );
    ok(
        &client,
        RequestBody::ThreadPin {
            thread_id: thread_pin.id.clone(),
        },
    );
    ok(
        &client,
        RequestBody::ThreadUnpin {
            thread_id: thread_pin.id.clone(),
        },
    );
    let tpid = thread_pin.id.clone();
    steady
        .database()
        .write(move |tx| db_threads::set_state(tx, &tpid, ThreadState::Idle))
        .unwrap();
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &thread_pin.id))
            .unwrap()
    );
}

#[test]
fn end_of_step_archive_hook_archives_immediately_defers_across_restart_and_skips_pinned() {
    let home = Home::new();
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();

    let idle_t = create_thread(&client, home.root(), None);
    let pinned_t = create_thread(&client, home.root(), None);
    let working_t = create_thread(&client, home.root(), None);

    ok(
        &client,
        RequestBody::ThreadPin {
            thread_id: pinned_t.id.clone(),
        },
    );
    let wid = working_t.id.clone();
    steady
        .database()
        .write(move |tx| db_threads::set_state(tx, &wid, ThreadState::Working))
        .unwrap();

    let iid = idle_t.id.clone();
    let pid = pinned_t.id.clone();
    let wid = working_t.id.clone();
    let (idle_res, pinned_res, working_res) = internal.call(&client, move |tx, profiles, now| {
        Ok((
            lifecycle::request_step_archive(tx, &iid, profiles, now)?,
            lifecycle::request_step_archive(tx, &pid, profiles, now)?,
            lifecycle::request_step_archive(tx, &wid, profiles, now)?,
        ))
    });
    assert_eq!((idle_res, pinned_res, working_res), (true, false, false));
    wait_for_thread_record(&client, index, &idle_t.id, "idle step archived", |r| {
        r["archived"] == true
    });
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &pinned_t.id))
            .unwrap()
    );
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &working_t.id))
            .unwrap()
    );

    // Deferred end-of-step archive survives a Steady restart and fires when Working ends.
    drop(client);
    drop(steady);
    let steady = home.start(base_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let wid = working_t.id.clone();
    steady
        .database()
        .write(move |tx| db_threads::set_state(tx, &wid, ThreadState::Idle))
        .unwrap();
    wait_for_thread_record(
        &client,
        index,
        &working_t.id,
        "working step archived after restart",
        |r| r["archived"] == true,
    );
}

#[test]
fn draft_sync_rename_title_user_set_and_shared_read_watermark() {
    let home = Home::new();
    let clear_bg = home.root().join("clear-bg");
    install_bg_and_title_claude(&home, &clear_bg);
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client_a, _) = home.connect();
    let (client_b, _) = home.connect();
    let index_a = client_a.subscribe_environment_index();
    let index_b = client_b.subscribe_environment_index();

    // New thread starts as an empty Draft and stays empty across restarts.
    let thread = create_thread(&client_a, home.root(), None);
    wait_for_thread_record(&client_b, index_b, &thread.id, "empty draft visible", |r| {
        r["empty"] == true && r.get("draft").is_none()
    });
    assert_eq!(
        ok(
            &client_a,
            RequestBody::ThreadSetDraft {
                thread_id: thread.id.clone(),
                text: Some("Unsent thought".to_owned()),
                attachments: None,
            }
        ),
        ResponseBody::ThreadDraftSet
    );
    wait_for_thread_record(
        &client_b,
        index_b,
        &thread.id,
        "draft synced to device B",
        |r| r["empty"] == true && r["draft"] == "Unsent thought",
    );

    // Restart preserves both `empty: true` and `draft`.
    drop(client_a);
    drop(client_b);
    let _ = index_a;
    drop(steady);
    let _steady = home.start(base_options(&home));
    let (client_a, _) = home.connect();
    let (client_b, _) = home.connect();
    let index_b = client_b.subscribe_environment_index();
    wait_for_thread_record(
        &client_b,
        index_b,
        &thread.id,
        "draft survives restart",
        |r| r["empty"] == true && r["draft"] == "Unsent thought",
    );

    // Empty string clears draft.
    ok(
        &client_a,
        RequestBody::ThreadSetDraft {
            thread_id: thread.id.clone(),
            text: Some(String::new()),
            attachments: None,
        },
    );
    wait_for_thread_record(&client_b, index_b, &thread.id, "draft cleared", |r| {
        r["empty"] == true && r.get("draft").is_none()
    });

    // Rename marks `title_user_set`, so Harness `custom_title` leaves it alone.
    assert_eq!(
        ok(
            &client_a,
            RequestBody::ThreadRename {
                thread_id: thread.id.clone(),
                title: Some("User chosen title".to_owned()),
            }
        ),
        ResponseBody::ThreadRenamed
    );
    ok(
        &client_a,
        RequestBody::ThreadSend {
            thread_id: thread.id.clone(),
            text: "Rename test".to_owned(),
            follow_up: None,
            attachments: Vec::new(),
        },
    );
    let rec = wait_for_thread_record(
        &client_b,
        index_b,
        &thread.id,
        "turn completed with head_seq",
        |r| r["state"] == "idle" && r["head_seq"].as_u64().is_some_and(|s| s >= 2),
    );
    assert_eq!(rec["title"], "User chosen title");
    assert_eq!(rec["read_seq"], 0);
    let head = rec["head_seq"].as_u64().unwrap();

    // Shared read watermark clamps to head_seq, syncs across Devices, and never moves back.
    assert_eq!(
        ok(
            &client_a,
            RequestBody::ThreadMarkRead {
                thread_id: thread.id.clone(),
                seq: 9999,
            }
        ),
        ResponseBody::ThreadMarkedRead
    );
    wait_for_thread_record(
        &client_b,
        index_b,
        &thread.id,
        "read_seq clamped to head",
        |r| r["read_seq"].as_u64() == Some(head),
    );
    ok(
        &client_a,
        RequestBody::ThreadMarkRead {
            thread_id: thread.id.clone(),
            seq: 1,
        },
    );
    std::thread::sleep(Duration::from_millis(80));
    let after = thread_record(&client_b, index_b, &thread.id).unwrap();
    assert_eq!(after["read_seq"].as_u64(), Some(head));
}

#[test]
fn delete_cleans_unreferenced_checkpoints_keeps_fork_refs_fires_hook_and_renames_worktree() {
    let home = Home::new();
    let repo = init_git_repo(&home.root().join("repo"));
    let (opts, deleted_events) = recording_options(&home);
    let steady = home.start(opts);
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    add_project(&client, &repo);

    // Create a parent Thread in a new Worktree.
    let parent = create_thread(
        &client,
        &repo,
        Some(WorkspaceStrategy::NewWorktree {
            base: Some("main".to_owned()),
            branch: None,
        }),
    );
    let worktree = steady
        .database()
        .read(|c| db_worktrees::of_thread(c, &parent.id))
        .unwrap()
        .expect("thread should have a Worktree");

    // Rename triggers Worktree branch naming (marks `is_named` via `worktrees::thread_titled`).
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadRename {
                thread_id: parent.id.clone(),
                title: Some("Lifecycle rename".to_owned()),
            }
        ),
        ResponseBody::ThreadRenamed
    );
    wait_for("worktree branch renamed from user title", || {
        steady
            .database()
            .read(|c| db_worktrees::get(c, worktree.id))
            .unwrap()
            .filter(|wt| wt.is_named && wt.branch.contains("lifecycle-rename"))
            .map(|_| ())
    });

    // Seed two checkpoint turns on `parent`, then create a live Fork referencing Turn 1's refs.
    let t1_start = format!("refs/stead/checkpoints/{}/turn-1/start", parent.id);
    let t1_end = format!("refs/stead/checkpoints/{}/turn-1/end", parent.id);
    let t2_start = format!("refs/stead/checkpoints/{}/turn-2/start", parent.id);
    let t2_end = format!("refs/stead/checkpoints/{}/turn-2/end", parent.id);
    let head_oid = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&repo)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    for ref_name in [&t1_start, &t1_end, &t2_start, &t2_end] {
        run_git(&repo, &["update-ref", ref_name, &head_oid]);
    }
    let pid = parent.id.clone();
    let repo_str = repo.to_string_lossy().into_owned();
    let oid = head_oid.clone();
    let (s1, e1, s2, e2) = (
        t1_start.clone(),
        t1_end.clone(),
        t2_start.clone(),
        t2_end.clone(),
    );
    let now = home.now();
    steady
        .database()
        .write(move |tx| {
            for (turn, sr, er) in [("turn-1", s1, e1), ("turn-2", s2, e2)] {
                db_checkpoints::record_start(
                    tx,
                    &db_checkpoints::NewTurnStart {
                        thread_id: pid.clone(),
                        turn_id: TurnId::new(turn),
                        repo: repo_str.clone(),
                        start_ref: stead_protocol::thread_log::CheckpointRef::new(sr),
                        start_commit: oid.clone(),
                        start_head: Some(oid.clone()),
                        start_reflog_count: 1,
                    },
                )?;
                db_checkpoints::record_end(
                    tx,
                    &pid,
                    &TurnId::new(turn),
                    &db_checkpoints::TurnEndUpdate {
                        end_ref: stead_protocol::thread_log::CheckpointRef::new(er),
                        end_commit: oid.clone(),
                        end_head: Some(oid.clone()),
                        pulled: false,
                        merged: false,
                    },
                )?;
            }
            // Add a live Fork whose log references Turn 1's checkpoint refs.
            let fork_id = ThreadId::new(stead_daemon::random::ulid(now).unwrap().to_string());
            let fork_thread = Thread {
                id: fork_id.clone(),
                project_id: None,
                cwd: repo_str,
                title: None,
                state: ThreadState::Idle,
                profile: "claude".to_owned(),
                model: None,
                effort: None,
                model_options: Default::default(),
                access_level: stead_protocol::thread::AccessLevel::FullAccess,
                plan_mode: false,
                parent: Some(Box::new(ThreadParent::Fork {
                    thread_id: pid.clone(),
                    item_id: ItemId::new("item-1"),
                })),
            };
            db_threads::create(tx, &fork_thread, now)?;
            harness_sessions::create_first(tx, &fork_id)?;
            thread_log::append(
                tx,
                &fork_id,
                thread_log::NewEntry {
                    timestamp: now,
                    turn_id: Some(TurnId::new("turn-1")),
                    body: stead_protocol::thread_log::EntryBody::Create {
                        item: stead_protocol::thread_log::Item {
                            id: ItemId::new("fork-diff"),
                            turn_id: Some(TurnId::new("turn-1")),
                            scope: None,
                            session_index: 0,
                            anchor: None,
                            origin: stead_protocol::thread_log::Origin::Live,
                            rewound_by: None,
                            resolution: None,
                            kind: ItemKind::TurnDiff {
                                start_ref: stead_protocol::thread_log::CheckpointRef::new(t1_start),
                                end_ref: stead_protocol::thread_log::CheckpointRef::new(t1_end),
                            },
                        },
                    },
                },
            )?;
            Ok(())
        })
        .unwrap();

    // Delete parent with `remove_worktree: true`.
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadDelete {
                thread_id: parent.id.clone(),
                remove_worktree: true,
            }
        ),
        ResponseBody::ThreadDeleted
    );
    wait_for_thread_deleted(&client, index, &parent.id);
    assert_eq!(
        steady
            .database()
            .read(|c| thread_log::last_seq(c, &parent.id))
            .unwrap(),
        None
    );

    // Cleanup hook fired with `worktree_id` and `remove_worktree: true`, and because no other
    // Thread uses the Worktree, Steady removes its directory and SQLite row.
    let hooks = deleted_events.lock().unwrap().clone();
    assert!(
        hooks.contains(&DeletedThread {
            thread_id: parent.id.clone(),
            worktree_id: Some(worktree.id),
            remove_worktree: true,
        }),
        "expected hook event, got {hooks:?}"
    );
    wait_for("deleted Thread's Worktree removed", || {
        let gone_in_db = steady
            .database()
            .read(|c| db_worktrees::get(c, worktree.id))
            .unwrap()
            .is_none();
        (gone_in_db && !Path::new(&worktree.path).exists()).then_some(())
    });

    // Unreferenced Turn 2 checkpoint refs are cleaned up; Fork-referenced Turn 1 refs remain.
    wait_for("turn-2 checkpoint refs deleted", || {
        let refs = list_refs(
            &repo,
            &format!("refs/stead/checkpoints/{}/", parent.id),
            None,
        )
        .unwrap();
        (!refs.iter().any(|r| r.contains("turn-2"))).then_some(())
    });
    assert!(
        ref_commit(
            &repo,
            &format!("refs/stead/checkpoints/{}/turn-1/start", parent.id),
            None
        )
        .unwrap()
        .is_some()
    );
    assert!(
        ref_commit(
            &repo,
            &format!("refs/stead/checkpoints/{}/turn-1/end", parent.id),
            None
        )
        .unwrap()
        .is_some()
    );
}

#[test]
fn pr_merged_while_pinned_does_not_archive_on_unpin_even_if_polled_later() {
    let home = Home::new();
    let steady = home.start(base_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();

    // Case 1: PR merges while pinned and forge polls before unpin.
    let thread_a = create_thread(&client, home.root(), None);
    record_pr_link(
        &steady,
        &thread_a.id,
        21,
        PullRequestState::Open,
        None,
        true,
        home.now(),
    );
    ok(
        &client,
        RequestBody::ThreadPin {
            thread_id: thread_a.id.clone(),
        },
    );
    home.advance_clock(Duration::from_secs(10));
    record_pr_link(
        &steady,
        &thread_a.id,
        21,
        PullRequestState::Merged,
        Some(home.now()),
        true,
        home.now(),
    );
    home.advance_clock(Duration::from_secs(10));
    ok(
        &client,
        RequestBody::ThreadUnpin {
            thread_id: thread_a.id.clone(),
        },
    );
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &thread_a.id))
            .unwrap()
    );

    // Case 2: PR merges while pinned, user unpins, and forge polls afterwards.
    let thread_b = create_thread(&client, home.root(), None);
    record_pr_link(
        &steady,
        &thread_b.id,
        22,
        PullRequestState::Open,
        None,
        true,
        home.now(),
    );
    ok(
        &client,
        RequestBody::ThreadPin {
            thread_id: thread_b.id.clone(),
        },
    );
    home.advance_clock(Duration::from_secs(10));
    let merged_while_pinned = home.now();
    home.advance_clock(Duration::from_secs(10));
    ok(
        &client,
        RequestBody::ThreadUnpin {
            thread_id: thread_b.id.clone(),
        },
    );
    home.advance_clock(Duration::from_secs(10));
    record_pr_link(
        &steady,
        &thread_b.id,
        22,
        PullRequestState::Merged,
        Some(merged_while_pinned),
        true,
        home.now(),
    );
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &thread_b.id))
            .unwrap()
    );

    // A new owned PR merging strictly after unpin still archives the Thread.
    home.advance_clock(Duration::from_secs(10));
    record_pr_link(
        &steady,
        &thread_b.id,
        23,
        PullRequestState::Open,
        None,
        true,
        home.now(),
    );
    home.advance_clock(Duration::from_secs(10));
    record_pr_link(
        &steady,
        &thread_b.id,
        23,
        PullRequestState::Merged,
        Some(home.now()),
        true,
        home.now(),
    );
    wait_for_thread_record(
        &client,
        index,
        &thread_b.id,
        "new PR after unpin archives",
        |r| r["archived"] == true,
    );
}

#[test]
fn deferred_archive_wakes_on_delegated_queue_cancel_manual_archive_holds_idle_child_queue_and_drops_requeued_stead_message()
 {
    let home = Home::new();
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();

    // 1. Deferred step archive wakes when a Delegated child's sole blocker clears via queue cancel.
    let parent = create_thread(&client, home.root(), None);
    let child = make_delegated_child(
        &internal,
        &client,
        &parent.id,
        home.root(),
        ThreadState::Idle,
    );
    let queued_id = ItemId::new("q-child-1");
    let cid = child.clone();
    let qid = queued_id.clone();
    steady
        .database()
        .write(move |tx| {
            stead_daemon::database::thread_queue::set(
                tx,
                &cid,
                &stead_protocol::thread::ThreadQueue {
                    messages: vec![stead_protocol::thread::QueuedMessage {
                        id: qid,
                        text: "waiting".to_owned(),
                        attachments: Vec::new(),
                    }],
                    held: false,
                },
            )
        })
        .unwrap();
    let pid = parent.id.clone();
    assert!(!internal.call(&client, move |tx, profiles, now| {
        lifecycle::request_step_archive(tx, &pid, profiles, now)
    }));
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &parent.id))
            .unwrap()
    );

    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadQueueCancel {
                thread_id: child,
                item_id: queued_id,
            }
        ),
        ResponseBody::ThreadQueueCancelled
    );
    wait_for_thread_record(
        &client,
        index,
        &parent.id,
        "parent archived when child queue cancelled",
        |r| r["archived"] == true,
    );

    // 2. Archiving a parent by hand holds an idle Delegated child's unheld queue.
    let parent2 = create_thread(&client, home.root(), None);
    let child2 = make_delegated_child(
        &internal,
        &client,
        &parent2.id,
        home.root(),
        ThreadState::Idle,
    );
    let cid2 = child2.clone();
    steady
        .database()
        .write(move |tx| {
            stead_daemon::database::thread_queue::set(
                tx,
                &cid2,
                &stead_protocol::thread::ThreadQueue {
                    messages: vec![stead_protocol::thread::QueuedMessage {
                        id: ItemId::new("q-child-2"),
                        text: "still queued".to_owned(),
                        attachments: Vec::new(),
                    }],
                    held: false,
                },
            )
        })
        .unwrap();
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadArchive {
                thread_id: parent2.id.clone(),
            }
        ),
        ResponseBody::ThreadArchived
    );
    assert!(
        steady
            .database()
            .read(|c| stead_daemon::database::thread_queue::get(c, &child2))
            .unwrap()
            .held
    );

    // 3. Requeuing an in-flight Stead message onto an archived Thread drops it instead of waiting.
    let archived_stead = create_thread(&client, home.root(), None);
    let item_id = ItemId::new("stead-item-inflight");
    let asid = archived_stead.id.clone();
    let iid = item_id.clone();
    let now = home.now();
    steady
        .database()
        .write(move |tx| {
            db_stead_messages::add(
                tx,
                &asid,
                &SteadMessage {
                    reasons: vec![SteadReason {
                        kind: SteadReasonKind::InterruptedTurn,
                        threads: Vec::new(),
                    }],
                    text: "In-flight Stead message".to_owned(),
                },
            )?;
            db_stead_messages::sent(tx, &asid, &iid)?;
            thread_log::append(
                tx,
                &asid,
                thread_log::NewEntry {
                    timestamp: now,
                    turn_id: None,
                    body: stead_protocol::thread_log::EntryBody::Create {
                        item: stead_protocol::thread_log::Item {
                            id: iid,
                            turn_id: None,
                            scope: None,
                            session_index: 0,
                            anchor: None,
                            origin: stead_protocol::thread_log::Origin::Live,
                            rewound_by: None,
                            resolution: None,
                            kind: ItemKind::UserMessage {
                                text: "In-flight Stead message".to_owned(),
                                attachments: Vec::new(),
                                withdrawn: false,
                                sender: Some(stead_protocol::thread_log::MessageSender::Stead {
                                    reasons: vec![SteadReason {
                                        kind: SteadReasonKind::InterruptedTurn,
                                        threads: Vec::new(),
                                    }],
                                }),
                            },
                        },
                    },
                },
            )?;
            Ok(())
        })
        .unwrap();
    ok(
        &client,
        RequestBody::ThreadArchive {
            thread_id: archived_stead.id.clone(),
        },
    );
    let asid = archived_stead.id.clone();
    steady
        .database()
        .write(move |tx| stead_daemon::threads::queue::put_back(tx, &asid, &[item_id], now))
        .unwrap();
    assert!(
        steady
            .database()
            .read(|c| db_stead_messages::waiting(c, &archived_stead.id))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn ephemeral_terminal_deleted_does_not_resurrect_and_open_on_archived_refused() {
    let home = Home::new();
    let steady = home.start(base_options(&home));
    let (client, _) = home.connect();
    let repo = init_git_repo(&home.root().join("repo-eph"));
    let project_id = add_project(&client, &repo);
    let thread = create_thread(&client, &repo, None);

    // Emit output immediately after launch and keep running briefly so runner output flushes
    // race the asynchronous close after `ThreadArchive` deletes the index record.
    let popup_id = open_shell_terminal(
        &client,
        &project_id,
        &thread.id,
        true,
        Some("i=0; while [ $i -lt 50 ]; do echo tick-$i; i=$((i+1)); sleep 0.02; done".to_owned()),
    );
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadArchive {
                thread_id: thread.id.clone(),
            }
        ),
        ResponseBody::ThreadArchived
    );
    wait_for("ephemeral terminal record deleted", || {
        steady
            .database()
            .read(|c| environment_index::get(c, TERMINAL_RECORD_KIND, popup_id.as_str()))
            .unwrap()
            .is_none()
            .then_some(())
    });
    std::thread::sleep(Duration::from_millis(250));
    let changes = steady
        .database()
        .read(|c| environment_index::changes_after(c, 0, 1000))
        .unwrap()
        .unwrap();
    let mut saw_delete = false;
    for recorded in changes {
        match recorded.change {
            IndexChange::Delete { kind, key }
                if kind == TERMINAL_RECORD_KIND && key == popup_id.as_str() =>
            {
                saw_delete = true;
            }
            IndexChange::Upsert { record }
                if record.kind == TERMINAL_RECORD_KIND && record.key == popup_id.as_str() =>
            {
                assert!(
                    !saw_delete,
                    "ephemeral Terminal was resurrected after deletion: {record:?}"
                );
            }
            _ => {}
        }
    }
    assert!(saw_delete);

    // Opening an ephemeral popup on an archived Thread is refused inside the commit tx.
    let req = client.request(RequestBody::TerminalOpen(Box::new(TerminalOpen {
        project_id: Some(project_id.clone()),
        thread_id: Some(thread.id.clone()),
        command: None,
        cwd: None,
        on_exit: TerminalOnExit::Close,
        ephemeral: true,
        input_file: None,
        placement: None,
    })));
    let archived_err = match outcome(&client, req) {
        Outcome::Error(err) => err,
        other => panic!("expected refusal on archived Thread, got {other:?}"),
    };
    assert!(
        archived_err.message.contains("archived"),
        "unexpected error: {archived_err:?}"
    );

    // Opening an ephemeral popup on a deleted Thread is refused with UnknownThread.
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadDelete {
                thread_id: thread.id.clone(),
                remove_worktree: false,
            }
        ),
        ResponseBody::ThreadDeleted
    );
    let req = client.request(RequestBody::TerminalOpen(Box::new(TerminalOpen {
        project_id: Some(project_id),
        thread_id: Some(thread.id),
        command: None,
        cwd: None,
        on_exit: TerminalOnExit::Close,
        ephemeral: true,
        input_file: None,
        placement: None,
    })));
    let deleted_err = match outcome(&client, req) {
        Outcome::Error(err) => err,
        other => panic!("expected UnknownThread on deleted Thread, got {other:?}"),
    };
    assert_eq!(deleted_err.code, ErrorCode::UnknownThread);
}

#[test]
fn delegated_held_stead_message_does_not_block_parent_and_scheduled_resume_blocks_auto_archive() {
    let home = Home::new();
    home.configure("[archive]\nafter_days = 1\n");
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();

    // 1. Parent + idle Delegated child whose queue is held with a waiting Stead message.
    let parent = create_thread(&client, home.root(), None);
    let child = make_delegated_child(
        &internal,
        &client,
        &parent.id,
        home.root(),
        ThreadState::Idle,
    );
    let cid = child.clone();
    steady
        .database()
        .write(move |tx| {
            thread_queue::set(
                tx,
                &cid,
                &stead_protocol::thread::ThreadQueue {
                    messages: Vec::new(),
                    held: true,
                },
            )?;
            db_stead_messages::add(
                tx,
                &cid,
                &SteadMessage {
                    reasons: vec![SteadReason {
                        kind: SteadReasonKind::InterruptedTurn,
                        threads: Vec::new(),
                    }],
                    text: "held child stead msg".to_owned(),
                },
            )?;
            Ok(())
        })
        .unwrap();

    // 2. Thread in WaitingForReset with a durable Scheduled resume timer still in the future
    // after advancing the clock past `after_days`.
    let scheduled = create_thread(&client, home.root(), None);
    let sid = scheduled.id.clone();
    let resume_at =
        Timestamp::from_unix_millis(home.now().unix_millis() + 7 * 24 * 3_600_000).unwrap();
    steady
        .database()
        .write(move |tx| {
            db_threads::set_state(tx, &sid, ThreadState::WaitingForReset)?;
            usage_limit_resumes::set_scheduled(tx, &sid, resume_at, 0)
        })
        .unwrap();

    // 3. Thread in WaitingForReset with an active in-flight probe (no DB timer row).
    let probing = create_thread(&client, home.root(), None);
    let prid = probing.id.clone();
    steady
        .database()
        .write(move |tx| {
            db_threads::set_state(tx, &prid, ThreadState::WaitingForReset)?;
            let mut mapping = harness_sessions::mapping(tx, &prid)?;
            mapping.begin_scheduled_resume(
                stead_harness::CommandId::new("cmd-probe"),
                ItemId::new("item-probe"),
                stead_daemon::mapper::MappedEntry {
                    turn_id: None,
                    body: stead_protocol::thread_log::EntryBody::Create {
                        item: stead_protocol::thread_log::Item {
                            id: ItemId::new("item-probe"),
                            turn_id: None,
                            scope: None,
                            session_index: 0,
                            anchor: None,
                            origin: stead_protocol::thread_log::Origin::Live,
                            rewound_by: None,
                            resolution: None,
                            kind: ItemKind::UserMessage {
                                text: "continue".to_owned(),
                                attachments: Vec::new(),
                                withdrawn: false,
                                sender: None,
                            },
                        },
                    },
                },
            );
            harness_sessions::set_mapping(tx, &prid, &mapping)
        })
        .unwrap();

    // Advance past after_days: parent archives (child's held Stead message does not deadlock it);
    // scheduled and probing Threads stay active.
    home.advance_clock(DAY);
    wait_for_thread_record(&client, index, &parent.id, "parent archived", |r| {
        r["archived"] == true
    });
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &scheduled.id))
            .unwrap()
    );
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &probing.id))
            .unwrap()
    );

    // Refusing the scheduled resume wakes the monitor and archives `scheduled` without advancing clock.
    let sid = scheduled.id.clone();
    steady
        .database()
        .write(move |tx| usage_limit_resumes::set_refused(tx, &sid))
        .unwrap();
    wait_for_thread_record(
        &client,
        index,
        &scheduled.id,
        "refused resume archived",
        |r| r["archived"] == true,
    );

    // Clearing the unwinding probe lets `probing` archive.
    let prid = probing.id.clone();
    steady
        .database()
        .write(move |tx| {
            let mut mapping = harness_sessions::mapping(tx, &prid)?;
            mapping.discard_scheduled_resume();
            harness_sessions::set_mapping(tx, &prid, &mapping)?;
            tx.recheck_archive();
            Ok(())
        })
        .unwrap();
    wait_for_thread_record(&client, index, &probing.id, "probe cleared archived", |r| {
        r["archived"] == true
    });
}

#[test]
fn monitor_wakes_on_pr_resolution_setup_failed_and_resume_clear() {
    let home = Home::new();
    // after_days = 0 keeps Monitor::run blocked indefinitely in inbox.recv() unless woken.
    home.configure("[archive]\nafter_days = 0\non_pr_close = true\n");
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();

    let t0 = home.now();
    let t1 = Timestamp::from_unix_millis(t0.unix_millis() + 60_000).unwrap();
    let t2 = Timestamp::from_unix_millis(t1.unix_millis() + 60_000).unwrap();

    // 1. Owned PR #2 still item IS NULL before owned PR #1 closes -> resolves to Item::Missing.
    let pr_missing = create_thread(&client, home.root(), None);
    let mid = pr_missing.id.clone();
    steady
        .database()
        .write(move |tx| links::link(tx, &mid, &owned_pr_ref(2), LinkedBy::Owner, t1))
        .unwrap();
    record_pr_link(
        &steady,
        &pr_missing.id,
        1,
        PullRequestState::Closed,
        Some(t1),
        true,
        t1,
    );
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &pr_missing.id))
            .unwrap()
    );
    let mid3 = pr_missing.id.clone();
    steady
        .database()
        .write(move |tx| {
            links::record(
                tx,
                &mid3,
                News {
                    branch: None,
                    items: vec![(owned_pr_ref(2), Item::Missing)],
                },
                true,
                t2,
            )
        })
        .unwrap();
    wait_for_thread_record(
        &client,
        index,
        &pr_missing.id,
        "pr_missing archived after PR #2 resolved Missing",
        |r| r["archived"] == true,
    );

    // 2. Owned PR #2 Open before owned PR #1 closes at t1 -> resolves Closed with closed_at < owned_since.
    let pr_old = create_thread(&client, home.root(), None);
    record_pr_link(
        &steady,
        &pr_old.id,
        11,
        PullRequestState::Open,
        None,
        true,
        t2,
    );
    record_pr_link(
        &steady,
        &pr_old.id,
        10,
        PullRequestState::Closed,
        Some(t1),
        true,
        t1,
    );
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &pr_old.id))
            .unwrap()
    );
    let old_closed = Timestamp::from_unix_millis(t0.unix_millis() - 10_000).unwrap();
    let oid3 = pr_old.id.clone();
    steady
        .database()
        .write(move |tx| {
            links::record(
                tx,
                &oid3,
                News {
                    branch: None,
                    items: vec![(
                        owned_pr_ref(11),
                        pr_item(11, PullRequestState::Closed, Some(old_closed)),
                    )],
                },
                true,
                t2,
            )
        })
        .unwrap();
    wait_for_thread_record(
        &client,
        index,
        &pr_old.id,
        "pr_old archived after PR #2 resolved closed before owned_since",
        |r| r["archived"] == true,
    );

    // 3. Owned PR #2 Open before owned PR #1 closes at t2 (> t1 cancelled_at) -> resolves Closed at t1 (<= cancelled_at).
    let pr_cancelled = create_thread(&client, home.root(), None);
    let pcid = pr_cancelled.id.clone();
    steady
        .database()
        .write(move |tx| db_threads::cancel_pending_auto_archive(tx, &pcid, t1))
        .unwrap();
    record_pr_link(
        &steady,
        &pr_cancelled.id,
        21,
        PullRequestState::Open,
        None,
        true,
        t0,
    );
    record_pr_link(
        &steady,
        &pr_cancelled.id,
        20,
        PullRequestState::Closed,
        Some(t2),
        true,
        t2,
    );
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &pr_cancelled.id))
            .unwrap()
    );
    let pcid2 = pr_cancelled.id.clone();
    steady
        .database()
        .write(move |tx| {
            links::record(
                tx,
                &pcid2,
                News {
                    branch: None,
                    items: vec![(
                        owned_pr_ref(21),
                        pr_item(21, PullRequestState::Closed, Some(t1)),
                    )],
                },
                true,
                t2,
            )
        })
        .unwrap();
    wait_for_thread_record(
        &client,
        index,
        &pr_cancelled.id,
        "pr_cancelled archived after PR #2 closed at or before cancel point",
        |r| r["archived"] == true,
    );

    // 4. Transition Working -> SetupFailed wakes monitor for pending step archive.
    let setup_failed = create_thread(&client, home.root(), None);
    let sfid = setup_failed.id.clone();
    internal.call(&client, move |tx, profiles, now| {
        db_threads::set_state(tx, &sfid, ThreadState::Working)?;
        assert!(!lifecycle::request_step_archive(tx, &sfid, profiles, now)?);
        Ok(())
    });
    let sfid = setup_failed.id.clone();
    steady
        .database()
        .write(move |tx| db_threads::set_state(tx, &sfid, ThreadState::SetupFailed))
        .unwrap();
    wait_for_thread_record(
        &client,
        index,
        &setup_failed.id,
        "setup_failed archived after state transition",
        |r| r["archived"] == true,
    );

    // 5. Clearing a scheduled usage-limit resume wakes monitor for pending step archive.
    let cleared = create_thread(&client, home.root(), None);
    let clid = cleared.id.clone();
    let resume_at = Timestamp::from_unix_millis(home.now().unix_millis() + 3_600_000).unwrap();
    internal.call(&client, move |tx, profiles, now| {
        db_threads::set_state(tx, &clid, ThreadState::WaitingForReset)?;
        usage_limit_resumes::set_scheduled(tx, &clid, resume_at, 0)?;
        assert!(!lifecycle::request_step_archive(tx, &clid, profiles, now)?);
        Ok(())
    });
    let clid = cleared.id.clone();
    steady
        .database()
        .write(move |tx| {
            usage_limit_resumes::clear(tx, &clid)?;
            Ok(())
        })
        .unwrap();
    wait_for_thread_record(
        &client,
        index,
        &cleared.id,
        "cleared resume archived",
        |r| r["archived"] == true,
    );
}

#[test]
fn step_archive_skips_waiting_on_user_without_deferring() {
    let home = Home::new();
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client, _) = home.connect();

    let waiting = create_thread(&client, home.root(), None);
    let wid = waiting.id.clone();
    let archived = internal.call(&client, move |tx, profiles, now| {
        db_threads::set_state(tx, &wid, ThreadState::WaitingOnUser)?;
        lifecycle::request_step_archive(tx, &wid, profiles, now)
    });
    assert!(!archived);
    let meta = steady
        .database()
        .read(|c| db_threads::metadata(c, &waiting.id))
        .unwrap()
        .unwrap();
    assert!(!meta.pending_step_archive);

    // Answering the user request (WaitingOnUser -> Idle) must NOT archive the Thread.
    let wid = waiting.id.clone();
    steady
        .database()
        .write(move |tx| db_threads::set_state(tx, &wid, ThreadState::Idle))
        .unwrap();
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &waiting.id))
            .unwrap()
    );
}

#[test]
fn archive_clears_auto_stead_messages_and_reactivation_releases_empty_queue() {
    let home = Home::new();
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client, _) = home.connect();

    // 1. Archiving an idle Thread with an empty queue leaves `queue.held == false`.
    let idle = create_thread(&client, home.root(), None);
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadArchive {
                thread_id: idle.id.clone(),
            }
        ),
        ResponseBody::ThreadArchived
    );
    assert!(
        !steady
            .database()
            .read(|c| thread_queue::get(c, &idle.id))
            .unwrap()
            .held
    );

    // 2. Archiving a Working Thread holds its empty queue; unarchiving releases it.
    let working = create_thread(&client, home.root(), None);
    let wid = working.id.clone();
    steady
        .database()
        .write(move |tx| {
            db_threads::set_state(tx, &wid, ThreadState::Working)?;
            let mut mapping = harness_sessions::mapping(tx, &wid)?;
            mapping.user_message_accepted(
                stead_harness::CommandId::new("cmd-working-archive"),
                ItemId::new("item-working-archive"),
            );
            harness_sessions::set_mapping(tx, &wid, &mapping)
        })
        .unwrap();
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadArchive {
                thread_id: working.id.clone(),
            }
        ),
        ResponseBody::ThreadArchived
    );
    assert!(
        steady
            .database()
            .read(|c| thread_queue::get(c, &working.id))
            .unwrap()
            .held
    );
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadUnarchive {
                thread_id: working.id.clone(),
            }
        ),
        ResponseBody::ThreadUnarchived
    );
    assert!(
        !steady
            .database()
            .read(|c| thread_queue::get(c, &working.id))
            .unwrap()
            .held
    );

    // 3. Auto-archiving drops waiting Stead messages, and pinning back releases an empty held queue.
    let auto_t = create_thread(&client, home.root(), None);
    let aid = auto_t.id.clone();
    let archived_now = internal.call(&client, move |tx, profiles, now| {
        db_threads::set_state(tx, &aid, ThreadState::WaitingForReset)?;
        thread_queue::set(
            tx,
            &aid,
            &stead_protocol::thread::ThreadQueue {
                messages: Vec::new(),
                held: true,
            },
        )?;
        db_stead_messages::add(
            tx,
            &aid,
            &SteadMessage {
                reasons: vec![SteadReason {
                    kind: SteadReasonKind::InterruptedTurn,
                    threads: Vec::new(),
                }],
                text: "auto drop me".to_owned(),
            },
        )?;
        lifecycle::request_step_archive(tx, &aid, profiles, now)
    });
    assert!(archived_now);
    assert!(
        steady
            .database()
            .read(|c| db_stead_messages::waiting(c, &auto_t.id))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadPin {
                thread_id: auto_t.id.clone(),
            }
        ),
        ResponseBody::ThreadPinned
    );
    assert!(
        !steady
            .database()
            .read(|c| thread_queue::get(c, &auto_t.id))
            .unwrap()
            .held
    );

    // 4. `queue::advance` skips archived Threads even with an unheld user message.
    let archived_q = create_thread(&client, home.root(), None);
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadArchive {
                thread_id: archived_q.id.clone(),
            }
        ),
        ResponseBody::ThreadArchived
    );
    let aqid = archived_q.id.clone();
    let before_seq = steady
        .database()
        .read(move |c| thread_log::last_seq(c, &aqid))
        .unwrap();
    let aqid = archived_q.id.clone();
    internal.call(&client, move |tx, profiles, now| {
        thread_queue::set(
            tx,
            &aqid,
            &stead_protocol::thread::ThreadQueue {
                messages: vec![stead_protocol::thread::QueuedMessage {
                    id: ItemId::new("q-archived"),
                    text: "should not send".to_owned(),
                    attachments: Vec::new(),
                }],
                held: false,
            },
        )?;
        let mapping = harness_sessions::mapping(tx, &aqid)?;
        stead_daemon::threads::queue::advance(tx, &aqid, &mapping, profiles, now)
    });
    let aqid = archived_q.id.clone();
    assert_eq!(
        steady
            .database()
            .read(move |c| thread_log::last_seq(c, &aqid))
            .unwrap(),
        before_seq
    );
    assert_eq!(
        steady
            .database()
            .read(|c| thread_queue::get(c, &archived_q.id))
            .unwrap()
            .messages
            .len(),
        1
    );
}

#[test]
fn non_ephemeral_terminal_open_spawn_and_worktree_setup_guard_archived_threads() {
    let home = Home::new();
    let repo = init_git_repo(&home.root().join("repo-term-arch"));
    home.configure(&format!(
        "[projects.\"{}\".worktree]\nsetup_command = \"exit 1\"\n",
        repo.display()
    ));
    let steady = home.start(base_options(&home));
    let (client, _) = home.connect();
    let project_id = add_project(&client, &repo);
    let thread = create_thread(&client, &repo, None);

    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadArchive {
                thread_id: thread.id.clone(),
            }
        ),
        ResponseBody::ThreadArchived
    );

    // 1. Direct non-ephemeral `terminal_open` on an archived Thread is refused without creating
    // a persisted Terminal or mutating the Thread's Open items layout.
    for placement in [
        TerminalOpenPlacement::ConversationPane,
        TerminalOpenPlacement::NewTab {
            position: NewTabPosition::End,
        },
    ] {
        let req = client.request(RequestBody::TerminalOpen(Box::new(TerminalOpen {
            project_id: Some(project_id.clone()),
            thread_id: Some(thread.id.clone()),
            command: None,
            cwd: None,
            on_exit: TerminalOnExit::Close,
            ephemeral: false,
            input_file: None,
            placement: Some(placement),
        })));
        let err = match outcome(&client, req) {
            Outcome::Error(err) => err,
            other => {
                panic!("expected refusal for non-ephemeral open on archived Thread, got {other:?}")
            }
        };
        assert_eq!(err.code, ErrorCode::TerminalSpawnFailed);
        assert!(
            err.message.contains("archived"),
            "unexpected error: {err:?}"
        );
    }

    // 2. Direct internal `Terminals::spawn` (persisted and ephemeral) and `spawn_worktree_setup`
    // against an archived Thread are also refused inside `spawn_inner`.
    let persisted_err = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: Some(project_id.clone()),
            thread_id: Some(thread.id.clone()),
            cwd: repo.clone(),
            kind: TerminalKind::Shell,
            command: TerminalCommand::Shell,
            ephemeral: false,
            on_exit: TerminalOnExit::Close,
            size: None,
            placement: Some(TerminalPlacement::ConversationPane),
            on_ended: None,
        })
        .expect_err("persisted spawn on archived Thread must fail");
    assert_eq!(persisted_err.code, ErrorCode::TerminalSpawnFailed);
    assert!(persisted_err.message.contains("archived"));

    let eph_err = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: Some(project_id.clone()),
            thread_id: Some(thread.id.clone()),
            cwd: repo.clone(),
            kind: TerminalKind::Shell,
            command: TerminalCommand::Shell,
            ephemeral: true,
            on_exit: TerminalOnExit::Close,
            size: None,
            placement: None,
            on_ended: None,
        })
        .expect_err("ephemeral spawn on archived Thread must fail");
    assert_eq!(eph_err.code, ErrorCode::TerminalSpawnFailed);
    assert!(eph_err.message.contains("archived"));

    let setup_err = steady
        .terminals()
        .spawn_worktree_setup(SpawnWorktreeSetup {
            project_id: project_id.clone(),
            thread_id: Some(thread.id.clone()),
            worktree_id: None,
            cwd: repo.clone(),
            command: "true".to_owned(),
            on_exit: TerminalOnExit::Keep,
            tab_name: Some("setup".to_owned()),
            size: None,
            on_ended: None,
        })
        .expect_err("spawn_worktree_setup on archived Thread must fail");
    assert_eq!(setup_err.code, ErrorCode::TerminalSpawnFailed);
    assert!(setup_err.message.contains("archived"));

    let stored_for_thread: Vec<_> = steady
        .database()
        .read(db_terminals::all)
        .unwrap()
        .into_iter()
        .filter(|t| t.thread_id.as_ref() == Some(&thread.id))
        .collect();
    assert!(stored_for_thread.is_empty());
    let layout = steady
        .database()
        .read(|c| open_items::thread_layout(c, &project_id, &thread.id))
        .unwrap()
        .expect("archived thread layout remains present");
    assert!(layout.conversation_pane.is_none());
    assert!(layout.tabs.is_empty());

    // 3. Worktree setup retried while `setup_thread_id` is archived must run setup without
    // attaching a setup Terminal or Tab to the archived Thread.
    let wt_thread = create_thread(
        &client,
        &repo,
        Some(WorkspaceStrategy::NewWorktree {
            base: None,
            branch: None,
        }),
    );
    let wt_id = steady
        .database()
        .read(|c| db_threads::worktree_id(c, &wt_thread.id))
        .unwrap()
        .expect("thread has worktree");
    wait_for("initial failing worktree setup settles", || {
        steady
            .database()
            .read(|c| db_worktrees::get(c, wt_id))
            .unwrap()
            .filter(|wt| wt.stage == db_worktrees::Stage::SetupFailed)
    });
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadArchive {
                thread_id: wt_thread.id.clone(),
            }
        ),
        ResponseBody::ThreadArchived
    );
    let revision = match ok(&client, RequestBody::SettingsText) {
        ResponseBody::SettingsText { revision, .. } => revision,
        other => panic!("unexpected response: {other:?}"),
    };
    assert!(matches!(
        ok(
            &client,
            RequestBody::SettingsReplace {
                base: revision,
                text: format!(
                    "[projects.\"{}\".worktree]\nsetup_command = \"echo ok\"\n",
                    repo.display()
                ),
            }
        ),
        ResponseBody::SettingsWritten { .. }
    ));
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadSetupRetry {
                thread_id: wt_thread.id.clone(),
            }
        ),
        ResponseBody::ThreadSetupRetried
    );
    let settled = wait_for("retried worktree setup succeeds", || {
        steady
            .database()
            .read(|c| db_worktrees::get(c, wt_id))
            .unwrap()
            .filter(|wt| wt.stage == db_worktrees::Stage::Ready)
    });
    assert!(
        steady
            .database()
            .read(|c| db_threads::is_archived(c, &wt_thread.id))
            .unwrap()
    );
    let setup_tid = settled
        .setup_terminal_id
        .expect("setup ran in a Project-level Terminal");
    let setup_term = steady
        .database()
        .read(|c| db_terminals::get(c, &setup_tid))
        .unwrap()
        .expect("setup terminal stored");
    assert_eq!(
        setup_term.thread_id, None,
        "setup Terminal must not attach to an archived Thread"
    );
    let wt_layout = steady
        .database()
        .read(|c| open_items::thread_layout(c, &project_id, &wt_thread.id))
        .unwrap()
        .expect("layout present");
    assert!(
        wt_layout.tabs.is_empty(),
        "archived Thread layout must not gain a setup Tab: {wt_layout:?}"
    );
}

#[test]
fn resume_now_and_resume_at_reset_reactivate_archived_threads_and_fire_one_skips_archived() {
    let home = Home::new();
    install_idle_claude(&home);
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();

    let t0 = home.now();
    let future_reset = Timestamp::from_unix_millis(t0.unix_millis() + 3_600_000).unwrap();
    let mark_waiting_for_reset = |thread_id: &ThreadId, resets_at: Option<Timestamp>| {
        let tid = thread_id.clone();
        internal.call(&client, move |tx, profiles, now| {
            let mapping = harness_sessions::mapping(tx, &tid)?;
            let event = stead_harness::Event::new(stead_harness::EventKind::UsageLimit {
                limit: Some("five_hour".to_owned()),
                resets_at: resets_at.map(|ts| stead_harness::Timestamp(ts.unix_millis())),
            });
            let mapped = stead_daemon::mapper::map_event(mapping, &event, || {
                stead_daemon::random::ulid(now).unwrap()
            });
            harness_sessions::set_mapping(tx, &tid, &mapped.state)?;
            db_threads::set_state(tx, &tid, mapped.state.thread_state())?;
            db_threads::set_resets_at(tx, &tid, resets_at)?;
            stead_daemon::threads::index::publish(tx, &tid, profiles, now)
        });
    };

    // 1. `ThreadResumeNow` on an archived `WaitingForReset` Thread reactivates it, cancels any
    // pending PR/step archive, and publishes `archived: false, state: "working"`.
    let resume_now_t = create_thread(&client, home.root(), None);
    mark_waiting_for_reset(&resume_now_t.id, Some(future_reset));
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadArchive {
                thread_id: resume_now_t.id.clone(),
            }
        ),
        ResponseBody::ThreadArchived
    );
    wait_for_thread_record(&client, index, &resume_now_t.id, "archived", |r| {
        r["archived"] == true
    });
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadResumeNow {
                thread_id: resume_now_t.id.clone(),
            }
        ),
        ResponseBody::ThreadResumed
    );
    let rec = wait_for_thread_record(
        &client,
        index,
        &resume_now_t.id,
        "resumed and unarchived",
        |r| r["archived"] == false && r["state"] == "working",
    );
    assert_eq!(rec["archived"], false);
    let meta = steady
        .database()
        .read(|c| db_threads::metadata(c, &resume_now_t.id))
        .unwrap()
        .unwrap();
    assert!(meta.archived_at.is_none());
    assert!(meta.pr_close_cancelled_at.is_some());

    // 2. `ThreadResumeAtReset` on an archived `WaitingForReset` Thread reactivates it, releases
    // an empty held queue, schedules the timer, and keeps a non-empty held queue held.
    let reset_empty = create_thread(&client, home.root(), None);
    mark_waiting_for_reset(&reset_empty.id, Some(future_reset));
    let reid = reset_empty.id.clone();
    steady
        .database()
        .write(move |tx| {
            thread_queue::set(
                tx,
                &reid,
                &stead_protocol::thread::ThreadQueue {
                    messages: Vec::new(),
                    held: true,
                },
            )
        })
        .unwrap();
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadArchive {
                thread_id: reset_empty.id.clone(),
            }
        ),
        ResponseBody::ThreadArchived
    );
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadResumeAtReset {
                thread_id: reset_empty.id.clone(),
            }
        ),
        ResponseBody::ThreadResumeScheduled {
            resume_at: future_reset,
        }
    );
    wait_for_thread_record(
        &client,
        index,
        &reset_empty.id,
        "reset_empty unarchived",
        |r| r["archived"] == false,
    );
    assert!(
        !steady
            .database()
            .read(|c| thread_queue::get(c, &reset_empty.id))
            .unwrap()
            .held
    );
    assert!(matches!(
        steady
            .database()
            .read(|c| usage_limit_resumes::get(c, &reset_empty.id))
            .unwrap(),
        Some(stead_protocol::thread::UsageLimitResume::Scheduled { resume_at, .. })
            if resume_at == future_reset
    ));

    // Calling `ThreadResumeAtReset` on an already-scheduled archived Thread reactivates it,
    // releases an empty held queue, and keeps the scheduled timer intact.
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadArchive {
                thread_id: reset_empty.id.clone(),
            }
        ),
        ResponseBody::ThreadArchived
    );
    wait_for_thread_record(
        &client,
        index,
        &reset_empty.id,
        "reset_empty archived again",
        |r| r["archived"] == true,
    );
    let reid = reset_empty.id.clone();
    steady
        .database()
        .write(move |tx| {
            usage_limit_resumes::set_scheduled(tx, &reid, future_reset, 0)?;
            thread_queue::set(
                tx,
                &reid,
                &stead_protocol::thread::ThreadQueue {
                    messages: Vec::new(),
                    held: true,
                },
            )
        })
        .unwrap();
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadResumeAtReset {
                thread_id: reset_empty.id.clone(),
            }
        ),
        ResponseBody::ThreadResumeScheduled {
            resume_at: future_reset,
        }
    );
    wait_for_thread_record(
        &client,
        index,
        &reset_empty.id,
        "already-scheduled reset_empty unarchived",
        |r| r["archived"] == false,
    );
    assert!(
        !steady
            .database()
            .read(|c| thread_queue::get(c, &reset_empty.id))
            .unwrap()
            .held
    );
    assert!(matches!(
        steady
            .database()
            .read(|c| usage_limit_resumes::get(c, &reset_empty.id))
            .unwrap(),
        Some(stead_protocol::thread::UsageLimitResume::Scheduled { resume_at, .. })
            if resume_at == future_reset
    ));

    let reset_queued = create_thread(&client, home.root(), None);
    mark_waiting_for_reset(&reset_queued.id, Some(future_reset));
    let rqid = reset_queued.id.clone();
    steady
        .database()
        .write(move |tx| {
            thread_queue::set(
                tx,
                &rqid,
                &stead_protocol::thread::ThreadQueue {
                    messages: vec![stead_protocol::thread::QueuedMessage {
                        id: ItemId::new("queued-while-limited"),
                        text: "wait for reset".to_owned(),
                        attachments: Vec::new(),
                    }],
                    held: true,
                },
            )
        })
        .unwrap();
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadArchive {
                thread_id: reset_queued.id.clone(),
            }
        ),
        ResponseBody::ThreadArchived
    );
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadResumeAtReset {
                thread_id: reset_queued.id.clone(),
            }
        ),
        ResponseBody::ThreadResumeScheduled {
            resume_at: future_reset,
        }
    );
    wait_for_thread_record(
        &client,
        index,
        &reset_queued.id,
        "reset_queued unarchived",
        |r| r["archived"] == false,
    );
    assert!(
        steady
            .database()
            .read(|c| thread_queue::get(c, &reset_queued.id))
            .unwrap()
            .held,
        "non-empty queued messages must remain held until the reset resume succeeds"
    );

    // 3. `fire_one` clears any scheduled resume timer on an archived Thread without starting a Turn.
    let archived_timer = create_thread(&client, home.root(), None);
    let past_reset = Timestamp::from_unix_millis(t0.unix_millis() - 1_000).unwrap();
    mark_waiting_for_reset(&archived_timer.id, Some(past_reset));
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadArchive {
                thread_id: archived_timer.id.clone(),
            }
        ),
        ResponseBody::ThreadArchived
    );
    let atid = archived_timer.id.clone();
    steady
        .database()
        .write(move |tx| usage_limit_resumes::set_scheduled(tx, &atid, past_reset, 0))
        .unwrap();
    wait_for(
        "archived Thread's due resume timer cleared by monitor",
        || {
            steady
                .database()
                .read(|c| usage_limit_resumes::get(c, &archived_timer.id))
                .unwrap()
                .is_none()
                .then_some(())
        },
    );
    assert!(
        steady
            .database()
            .read(|c| db_threads::is_archived(c, &archived_timer.id))
            .unwrap()
    );
    assert!(
        steady
            .database()
            .read(|c| outbox::unsent(c, &archived_timer.id))
            .unwrap()
            .is_empty()
    );
    assert!(
        !steady
            .database()
            .read(|c| harness_sessions::mapping(c, &archived_timer.id))
            .unwrap()
            .has_scheduled_resume()
    );

    // 4. `ThreadResumeNow` on the suppressed-probe branch reactivates an archived Thread before
    // queueing the UsageLimitReset Stead message so it isn't silently dropped by `queue::advance`.
    let suppressed_t = create_thread(&client, home.root(), None);
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadArchive {
                thread_id: suppressed_t.id.clone(),
            }
        ),
        ResponseBody::ThreadArchived
    );
    let stid = suppressed_t.id.clone();
    steady
        .database()
        .write(move |tx| {
            let mut mapping = harness_sessions::mapping(tx, &stid)?;
            mapping.begin_scheduled_resume(
                stead_harness::CommandId::new("cmd-suppressed-archived"),
                ItemId::new("item-suppressed-archived"),
                stead_daemon::mapper::MappedEntry {
                    turn_id: None,
                    body: stead_protocol::thread_log::EntryBody::Create {
                        item: stead_protocol::thread_log::Item {
                            id: ItemId::new("item-suppressed-archived"),
                            turn_id: None,
                            scope: None,
                            session_index: 0,
                            anchor: None,
                            origin: stead_protocol::thread_log::Origin::Live,
                            rewound_by: None,
                            resolution: None,
                            kind: ItemKind::UserMessage {
                                text: "probe".to_owned(),
                                attachments: Vec::new(),
                                withdrawn: false,
                                sender: None,
                            },
                        },
                    },
                },
            );
            mapping.cancel_scheduled_resume();
            harness_sessions::set_mapping(tx, &stid, &mapping)?;
            db_threads::set_state(tx, &stid, ThreadState::WaitingForReset)
        })
        .unwrap();
    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadResumeNow {
                thread_id: suppressed_t.id.clone(),
            }
        ),
        ResponseBody::ThreadResumed
    );
    wait_for_thread_record(
        &client,
        index,
        &suppressed_t.id,
        "suppressed-probe Thread reactivated",
        |r| r["archived"] == false,
    );
    assert!(
        !steady
            .database()
            .read(|c| db_stead_messages::waiting(c, &suppressed_t.id))
            .unwrap()
            .is_empty(),
        "suppressed-probe ResumeNow must queue the UsageLimitReset Stead message"
    );
    // Once the unwinding probe finishes, `queue::advance` dispatches the queued resume onto the
    // reactivated Thread.
    let stid = suppressed_t.id.clone();
    internal.call(&client, move |tx, profiles, now| {
        let mut mapping = harness_sessions::mapping(tx, &stid)?;
        mapping.discard_scheduled_resume();
        harness_sessions::set_mapping(tx, &stid, &mapping)?;
        stead_daemon::threads::queue::advance(tx, &stid, &mapping, profiles, now)
    });
    assert!(
        steady
            .database()
            .read(|c| db_stead_messages::waiting(c, &suppressed_t.id))
            .unwrap()
            .is_empty()
    );
    wait_for_thread_record(
        &client,
        index,
        &suppressed_t.id,
        "suppressed-probe Thread starts Working after probe settles",
        |r| r["archived"] == false && r["state"] == "working",
    );
}

#[test]
fn manual_archive_drops_delegated_stead_message_without_holding_empty_queue() {
    let home = Home::new();
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client, _) = home.connect();

    let parent = create_thread(&client, home.root(), None);
    let stead_only_child = make_delegated_child(
        &internal,
        &client,
        &parent.id,
        home.root(),
        ThreadState::Idle,
    );
    let user_queued_child = make_delegated_child(
        &internal,
        &client,
        &parent.id,
        home.root(),
        ThreadState::Idle,
    );
    let scid = stead_only_child.clone();
    let ucid = user_queued_child.clone();
    steady
        .database()
        .write(move |tx| {
            db_stead_messages::add(
                tx,
                &scid,
                &SteadMessage {
                    reasons: vec![SteadReason {
                        kind: SteadReasonKind::InterruptedTurn,
                        threads: Vec::new(),
                    }],
                    text: "child stead message".to_owned(),
                },
            )?;
            thread_queue::set(
                tx,
                &ucid,
                &stead_protocol::thread::ThreadQueue {
                    messages: vec![stead_protocol::thread::QueuedMessage {
                        id: ItemId::new("child-user-msg"),
                        text: "queued user message".to_owned(),
                        attachments: Vec::new(),
                    }],
                    held: false,
                },
            )?;
            Ok(())
        })
        .unwrap();

    assert_eq!(
        ok(
            &client,
            RequestBody::ThreadArchive {
                thread_id: parent.id,
            }
        ),
        ResponseBody::ThreadArchived
    );

    assert!(
        steady
            .database()
            .read(|c| db_stead_messages::waiting(c, &stead_only_child))
            .unwrap()
            .is_empty()
    );
    assert!(
        !steady
            .database()
            .read(|c| thread_queue::get(c, &stead_only_child))
            .unwrap()
            .held,
        "idle Delegated child with no user messages must not be left with an empty held queue"
    );
    assert!(
        steady
            .database()
            .read(|c| thread_queue::get(c, &user_queued_child))
            .unwrap()
            .held,
        "idle Delegated child with queued user messages must have its queue held"
    );
}

#[test]
fn project_link_and_unlink_wake_idle_archive_monitor() {
    let home = Home::new();
    let repo = init_git_repo(&home.root().join("repo-link-wake"));
    // Global after_days = 0 keeps the Monitor blocked in inbox.recv() unless woken.
    home.configure(&format!(
        "[archive]\nafter_days = 0\n\n[projects.\"{}\".archive]\nafter_days = 1\n",
        repo.display()
    ));
    let steady = home.start(base_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let project_id = add_project(&client, &repo);

    // 1. Linking an old unlinked Thread to a Project with a stricter `after_days` override wakes
    // the idle monitor immediately without advancing the clock further.
    let unlinked = create_thread(&client, home.root(), None);
    assert!(unlinked.project_id.is_none());
    home.advance_clock(2 * DAY);
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &unlinked.id))
            .unwrap()
    );

    let uid = unlinked.id.clone();
    let repo_str = repo.to_string_lossy().into_owned();
    let now = home.now();
    let linked = steady
        .database()
        .write(move |tx| db_threads::link_to_project_at(tx, &uid, &repo_str, now))
        .unwrap();
    assert!(linked);
    wait_for_thread_record(
        &client,
        index,
        &unlinked.id,
        "linked Thread archived by Project override",
        |r| r["archived"] == true,
    );

    // 2. Unlinking an old Thread from a Project with `after_days = 0` back to global
    // `after_days = 1` wakes the idle monitor immediately as well.
    let revision = match ok(&client, RequestBody::SettingsText) {
        ResponseBody::SettingsText { revision, .. } => revision,
        other => panic!("unexpected response: {other:?}"),
    };
    assert!(matches!(
        ok(
            &client,
            RequestBody::SettingsReplace {
                base: revision,
                text: format!(
                    "[archive]\nafter_days = 1\n\n[projects.\"{}\".archive]\nafter_days = 0\n",
                    repo.display()
                ),
            }
        ),
        ResponseBody::SettingsWritten { .. }
    ));

    let in_project = create_thread(&client, &repo, None);
    assert_eq!(in_project.project_id, Some(project_id.clone()));
    home.advance_clock(2 * DAY);
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !steady
            .database()
            .read(|c| db_threads::is_archived(c, &in_project.id))
            .unwrap()
    );

    let pid = project_id.clone();
    let unlinked_ids = steady
        .database()
        .write(move |tx| db_threads::unlink_project(tx, &pid))
        .unwrap();
    assert!(unlinked_ids.contains(&in_project.id));
    wait_for_thread_record(
        &client,
        index,
        &in_project.id,
        "unlinked Thread archived by global after_days",
        |r| r["archived"] == true,
    );
}

#[test]
fn rewind_while_archived_pi_thread_is_stopping_and_resume_skip_archived_outbox() {
    let home = Home::new();
    let pi = FakePi::install(&home, &pi_scenario(&["Reply one", "Reply two"]));
    let internal = Internal::default();
    let steady = home.start(internal.options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();

    let thread = match ok(
        &client,
        RequestBody::ThreadCreate {
            cwd: home.root().to_string_lossy().into_owned(),
            title: None,
            options: Some(Box::new(stead_protocol::thread::ThreadOptions {
                profile: Some("pi".to_owned()),
                ..stead_protocol::thread::ThreadOptions::default()
            })),
            workspace: None,
        },
    ) {
        ResponseBody::ThreadCreated { thread } => *thread,
        other => panic!("unexpected response: {other:?}"),
    };

    // Run two completed Turns so the Pi Thread has a live process and `PiEntryId` anchors.
    for text in ["First prompt", "Second prompt"] {
        ok(
            &client,
            RequestBody::ThreadSend {
                thread_id: thread.id.clone(),
                text: text.to_owned(),
                follow_up: None,
                attachments: Vec::new(),
            },
        );
        wait_for("turn finishes", || {
            let (_, items) = steady
                .database()
                .read(|c| thread_log::snapshot(c, &thread.id))
                .unwrap()?;
            let expected_turns = if text == "First prompt" { 1 } else { 2 };
            let finished = items
                .as_slice()
                .iter()
                .filter(|item| matches!(item.kind, ItemKind::TurnFinished { .. }))
                .count();
            (finished == expected_turns).then_some(())
        });
    }
    assert_eq!(pi.launches().len(), 1);
    assert!(
        steady
            .database()
            .read(|c| harness_sessions::current(c, &thread.id))
            .unwrap()
            .process
            .is_some(),
        "Pi process must still be live before archiving"
    );
    let turn1_asst_id = steady
        .database()
        .read(|c| thread_log::snapshot(c, &thread.id))
        .unwrap()
        .unwrap()
        .1
        .as_slice()
        .iter()
        .find(|item| {
            matches!(
                &item.kind,
                ItemKind::AssistantMessage { text } if text == "Reply one"
            )
        })
        .expect("Turn 1 assistant message")
        .id
        .clone();

    // Archive and immediately rewind in the teardown window while `current_session.process` is
    // still `Some` and `mapping.stopping` is `true`.
    let tid = thread.id.clone();
    let target = turn1_asst_id.clone();
    internal.call(&client, move |tx, profiles, now| {
        assert_eq!(
            lifecycle::archive(tx, &tid, profiles, now)?,
            Outcome::Result(ResponseBody::ThreadArchived)
        );
        assert!(harness_sessions::current(tx, &tid)?.process.is_some());
        assert!(harness_sessions::mapping(tx, &tid)?.is_stopping());
        let outcome = stead_daemon::threads::rewind(
            tx,
            &tid,
            &target,
            RewindMode::ConversationOnly,
            profiles,
            now,
        )?;
        assert!(matches!(
            outcome,
            Outcome::Result(ResponseBody::ThreadRewound { .. })
        ));
        Ok(())
    });

    // The stopping holder exits cleanly, transitions to a Rewind Handoff session, leaves the
    // outbox empty, and never launches a replacement live Harness holder on the archived Thread.
    wait_for("stopping Pi holder exits", || {
        let session = steady
            .database()
            .read(|c| harness_sessions::current(c, &thread.id))
            .unwrap();
        let open = steady.database().read(holders::open_for_threads).unwrap();
        (session.process.is_none() && open.is_empty()).then_some(())
    });
    wait_for_thread_record(&client, index, &thread.id, "stays archived", |r| {
        r["archived"] == true
    });
    let session = steady
        .database()
        .read(|c| harness_sessions::current(c, &thread.id))
        .unwrap();
    assert_eq!(session.index, 1);
    assert_eq!(
        session.start,
        Some(
            stead_daemon::database::harness_sessions::SessionStart::Handoff {
                reason: stead_protocol::thread_log::HandoffReason::Rewind,
            }
        )
    );
    assert!(
        steady
            .database()
            .read(|c| outbox::unsent(c, &thread.id))
            .unwrap()
            .is_empty()
    );
    assert!(
        !steady
            .database()
            .read(|c| outbox::wants_process(c, &thread.id))
            .unwrap()
    );
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        pi.launches().len(),
        1,
        "rewinding an archived stopping Pi Thread must never spawn a new Harness holder"
    );

    // Even if a stale command exists in `outbox` on the archived Thread across a Steady restart,
    // `Harnesses::resume` / `outbox::wants_process` must not spawn a Harness holder.
    let tid = thread.id.clone();
    steady
        .database()
        .write(move |tx| {
            outbox::push(
                tx,
                &tid,
                &stead_harness::Command::new(
                    stead_harness::CommandId::new("stale-archived-rewind"),
                    stead_harness::CommandBody::RewindTo {
                        anchor: stead_harness::Anchor::pi_entry_id("stale"),
                    },
                ),
            )
        })
        .unwrap();
    drop(client);
    drop(steady);

    let steady = home.start(internal.options(&home));
    std::thread::sleep(Duration::from_millis(250));
    assert!(
        !steady
            .database()
            .read(|c| outbox::wants_process(c, &thread.id))
            .unwrap()
    );
    assert!(
        steady
            .database()
            .read(|c| harness_sessions::current(c, &thread.id))
            .unwrap()
            .process
            .is_none()
    );
    assert!(
        steady
            .database()
            .read(holders::open_for_threads)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        pi.launches().len(),
        1,
        "restarting Steady with a stale outbox command on an archived Thread must not launch a holder"
    );
}
