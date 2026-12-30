//! Workflow SQLite persistence: migration, `database::workflows` definitions, `JournalStore`
//! over Steady's single-writer `WriteTx`, shared-transaction atomicity, and `stead-engine` Runs
//! across database reopens.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::future::poll_fn;
use std::path::PathBuf;
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Poll, Waker};
use std::time::Duration;

use serde::Deserialize;
use serde::de::IntoDeserializer;
use serde_json::{Map, Value, json};
use stead_daemon::database::{
    Database, MIGRATIONS, WriteTx, environment_index, outbox, threads, workflows,
};
use stead_daemon::needs_you::{self, Content, Kind, NewItem, Owner};
use stead_daemon::settings::{
    registry as settings_registry, sections::Workflows as WorkflowsConfig,
};
use stead_engine::{
    CallKind, CallOutcome, CallRecord, ClockKey, ClockRead, ClockSource, ConcurrencyPlace,
    ConsoleLevel, ConsoleLine, ConsoleLog, DeletedKeyReceipt, Engine, ExecOutput, ExecRequest,
    HostError, JournalStore, JsError, JsErrorKind, LoadedFolder, MetadataChange, MetadataUpdate,
    NewRun, PoolPlace, Retrying, Run, RunEnd, RunError, RunId, RunOutcome, RunState, RunSubject,
    RunsFilter, Settled, StackFrame, StoreEntry, TimeZone, Timer, TimerTarget, VersionHash,
    VersionSource, WorkflowHost, load_folder,
};
use stead_harness::{Command, CommandId};
use stead_protocol::Timestamp;
use stead_protocol::environment_index::IndexRecord;
use stead_protocol::thread::{AccessLevel, RunId as ProtocolRunId, Thread, ThreadState};
use stead_protocol::thread_log::ThreadId;
use tempfile::{TempDir, tempdir};

const START_MS: i64 = 1_767_225_600_000;

fn ts(ms: i64) -> Timestamp {
    Timestamp::from_unix_millis(ms).expect("valid timestamp")
}

/// On-disk SQLite database that tests can drop and reopen at the same path.
struct DbDir {
    _dir: TempDir,
    db_path: PathBuf,
    note_path: PathBuf,
}

impl DbDir {
    fn new() -> Self {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("steady.db");
        let note_path = dir.path().join("state").join("progress");
        fs::create_dir_all(note_path.parent().unwrap()).unwrap();
        Self {
            _dir: dir,
            db_path,
            note_path,
        }
    }

    fn open(&self) -> Database {
        self.open_migrations(MIGRATIONS)
    }

    fn open_migrations(&self, migrations: &[&str]) -> Database {
        Database::open(
            &self.db_path,
            &self.note_path,
            migrations,
            ts(START_MS),
            |_| (),
        )
        .unwrap()
    }
}

fn hash(text: &str) -> VersionHash {
    let de: serde::de::value::StrDeserializer<'_, serde::de::value::Error> =
        text.into_deserializer();
    VersionHash::deserialize(de).unwrap()
}

fn sample_run(id: &str, workflow: &str, key: Option<&str>, created_at: i64) -> Run {
    Run {
        id: RunId::new(id),
        workflow: workflow.to_owned(),
        key: key.map(str::to_owned),
        version: hash("v1-hash"),
        upgrade_to: None,
        payload: json!({ "n": 1 }),
        title: None,
        tags: Vec::new(),
        subject: None,
        state: RunState::Running,
        end: None,
        stop_agents: false,
        result: None,
        error: None,
        resumes: 0,
        created_at,
        started_at: None,
        finished_at: None,
    }
}

fn sample_thread(id: &str) -> Thread {
    Thread {
        id: ThreadId::new(id),
        project_id: None,
        cwd: "/tmp/project".to_owned(),
        title: Some("Workflow step".to_owned()),
        state: ThreadState::Idle,
        profile: "claude".to_owned(),
        model: None,
        effort: None,
        model_options: BTreeMap::new(),
        access_level: AccessLevel::FullAccess,
        plan_mode: false,
        parent: None,
    }
}

async fn load_folder_from_files(files: &[(&str, &str)]) -> stead_engine::LoadedFolder {
    let dir = tempdir().unwrap();
    for (rel, content) in files {
        let path = dir.path().join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, content).unwrap();
    }
    load_folder(dir.path()).await.unwrap()
}

#[tokio::test]
async fn migration_upgrades_existing_database_and_persists_definitions_across_reopen() {
    let db_dir = DbDir::new();
    // Open at schema version 25 (immediately before workflow tables) and close.
    {
        let _old = db_dir.open_migrations(&MIGRATIONS[..25]);
    }

    let folder = load_folder_from_files(&[
        (
            "_lib/helper.ts",
            "export const label: string = 'needs-approval';\n",
        ),
        ("empty.ts", "export default [];\n"),
        (
            "suite.ts",
            r#"import { workflow, every, daily, s } from "stead";
import { label } from "./_lib/helper";

const first = workflow("alpha", {
    payload: s.object({ issue: s.string() }),
    returns: s.number(),
    triggers: [every("5m")],
    resumeAfter: ["1m", "5m"],
    asks: { approve: label },
    concurrency: 2,
    onEnd: async () => {},
}, async () => 1);

const second = workflow("beta", {
    triggers: [daily("09:00", { weekdays: ["mon", "fri"] })],
}, async () => {});

export default [first, second];
"#,
        ),
    ])
    .await;

    {
        let db = db_dir.open();
        let saved = folder.clone();
        db.write(move |tx| workflows::replace_definitions(tx, &saved))
            .unwrap();
    }

    // Reopen and verify definitions, order, and full source closure survived.
    let db = db_dir.open();
    let loaded_entries = db.read(workflows::loaded_entries).unwrap();
    assert_eq!(loaded_entries, folder.entries());

    let defs = db.read(workflows::definitions).unwrap();
    assert_eq!(defs.len(), 2);
    assert_eq!(defs[0].definition.name, "alpha");
    assert_eq!(defs[1].definition.name, "beta");

    let alpha = db
        .read(|conn| workflows::definition(conn, "alpha"))
        .unwrap();
    assert_eq!(alpha.as_ref(), folder.workflow("alpha"));
    assert_eq!(
        db.read(|conn| workflows::definition(conn, "missing"))
            .unwrap(),
        None
    );

    // Replacing definitions drops removed ones (including empty entries) while keeping historical
    // version sources.
    let old_version = folder.entry("suite.ts").unwrap().version.clone();
    let empty_version = folder.entry("empty.ts").unwrap().version.clone();
    let smaller = load_folder_from_files(&[(
        "only.ts",
        r#"import { workflow } from "stead";
export default workflow("gamma", {}, async () => {});
"#,
    )])
    .await;
    let replacement = smaller.clone();
    db.write(move |tx| workflows::replace_definitions(tx, &replacement))
        .unwrap();

    assert_eq!(
        db.read(workflows::loaded_entries).unwrap(),
        smaller.entries()
    );
    assert_eq!(
        db.read(|conn| workflows::definition(conn, "alpha"))
            .unwrap(),
        None
    );
    let kept_source = db
        .read(|conn| workflows::version(conn, &old_version))
        .unwrap();
    assert!(kept_source.is_some());
    assert!(
        db.read(|conn| workflows::version(conn, &empty_version))
            .unwrap()
            .is_some()
    );
}

#[test]
fn journal_store_round_trips_runs_calls_clocks_metadata_pools_concurrency_store_and_timers_across_reopen()
 {
    let db_dir = DbDir::new();

    let version_source = VersionSource {
        version: hash("v1-hash"),
        entry_path: "triage.ts".to_owned(),
        sources: BTreeMap::from([
            ("triage.ts".to_owned(), "export default 1;\n".to_owned()),
            ("_lib/a.ts".to_owned(), "export const a = 2;\n".to_owned()),
        ]),
    };

    let deleted_error = JsError {
        name: Some("DeletedKeyError".to_owned()),
        message: "key was deleted".to_owned(),
        stack: "DeletedKeyError: key was deleted\n    at triage.ts:12:4".to_owned(),
        frames: vec![StackFrame {
            function: Some("run".to_owned()),
            file: "triage.ts".to_owned(),
            line: Some(12),
            column: Some(4),
        }],
        kind: Some(Box::new(JsErrorKind::DeletedKey {
            workflow: "triage".to_owned(),
            key: "issue#1".to_owned(),
        })),
    };

    let run_undef = Run {
        id: RunId::new("run-undef"),
        workflow: "triage".to_owned(),
        key: Some("triage/100%_raw_key".to_owned()),
        version: hash("v1-hash"),
        upgrade_to: Some(hash("v2-hash")),
        payload: json!({ "ratio": 0.1 + 0.2, "nested": [true, null] }),
        title: Some("Undefined result".to_owned()),
        tags: vec!["urgent".to_owned(), "repo:stead".to_owned()],
        subject: Some(RunSubject::Url(
            "https://github.com/soodoh/stead/issues/286".to_owned(),
        )),
        state: RunState::Completed,
        end: Some(RunEnd {
            outcome: RunOutcome::Completed,
            reason: None,
        }),
        stop_agents: false,
        result: None, // JS `undefined`
        error: None,
        resumes: 2,
        created_at: 1000,
        started_at: Some(1500),
        finished_at: Some(2000),
    };

    let run_null = Run {
        id: RunId::new("run-null"),
        workflow: "triage".to_owned(),
        key: Some("triage/null".to_owned()),
        version: hash("v1-hash"),
        upgrade_to: None,
        payload: json!(null),
        title: Some("Null result".to_owned()),
        tags: vec!["repo:stead".to_owned()],
        subject: Some(RunSubject::Thread {
            thread_id: "thr-42".to_owned(),
        }),
        state: RunState::Held,
        end: Some(RunEnd {
            outcome: RunOutcome::Cancelled,
            reason: Some("timed out".to_owned()),
        }),
        stop_agents: true,
        result: Some(Value::Null), // JS `null`, distinct from `undefined`
        error: Some(deleted_error.clone()),
        resumes: 4,
        created_at: 1200,
        started_at: None,
        finished_at: None,
    };

    let call_undef = CallRecord {
        name: "step-undef".to_owned(),
        kind: CallKind::Step,
        on_end: false,
        started_at: 1500,
        due_at: None,
        entered_order: None,
        retrying: None,
        settled: Some(Settled {
            order: 0,
            at: 1510,
            outcome: CallOutcome::Done { value: None },
        }),
        console: ConsoleLog {
            lines: vec![ConsoleLine {
                level: ConsoleLevel::Log,
                text: "hello".to_owned(),
            }],
            truncated: false,
        },
    };

    let call_null = CallRecord {
        name: "step-null".to_owned(),
        kind: CallKind::StepTry,
        on_end: true,
        started_at: 1520,
        due_at: Some(1600),
        entered_order: Some(3),
        retrying: Some(Retrying {
            failed: 2,
            error: deleted_error.clone(),
            next_at: 1700,
        }),
        settled: Some(Settled {
            order: 1,
            at: 1530,
            outcome: CallOutcome::Done {
                value: Some(Value::Null),
            },
        }),
        console: ConsoleLog {
            lines: vec![ConsoleLine {
                level: ConsoleLevel::Warn,
                text: "warned".to_owned(),
            }],
            truncated: true,
        },
    };

    let call_failed = CallRecord {
        name: "pool-wait".to_owned(),
        kind: CallKind::Pool,
        on_end: false,
        started_at: 1540,
        due_at: None,
        entered_order: Some(4),
        retrying: None,
        settled: Some(Settled {
            order: 2,
            at: 1550,
            outcome: CallOutcome::Failed {
                error: deleted_error,
                calls: vec!["step-undef".to_owned(), "inner".to_owned()],
                retry: true,
            },
        }),
        console: ConsoleLog::default(),
    };

    let call_sleep = CallRecord {
        name: "nap".to_owned(),
        kind: CallKind::Sleep,
        on_end: false,
        started_at: 1560,
        due_at: Some(2560),
        entered_order: None,
        retrying: None,
        settled: None,
        console: ConsoleLog::default(),
    };

    let exact_float = f64::from_bits(0x3fd5_5555_5555_5556); // 1/3 + 1 ULP
    let clock_none = ClockRead {
        key: ClockKey {
            source: ClockSource::Random,
            on_end: false,
            after: None,
            ordinal: 0,
        },
        value: exact_float,
    };
    let clock_empty_after = ClockRead {
        key: ClockKey {
            source: ClockSource::Random,
            on_end: false,
            after: Some(String::new()),
            ordinal: 0,
        },
        value: 0.25,
    };
    let clock_after_body = ClockRead {
        key: ClockKey {
            source: ClockSource::Now,
            on_end: false,
            after: Some("step-undef".to_owned()),
            ordinal: 0,
        },
        value: 1_767_225_600_123.0,
    };
    let clock_after_on_end = ClockRead {
        key: ClockKey {
            source: ClockSource::Random,
            on_end: true,
            after: Some("step-undef".to_owned()),
            ordinal: 0,
        },
        value: 0.75,
    };

    let meta_1 = MetadataUpdate {
        sequence: 1,
        at: 1505,
        on_end: false,
        step: Some("step-undef".to_owned()),
        after: None,
        ordinal: 0,
        change: MetadataChange::Tags(vec!["a".to_owned(), "b".to_owned()]),
    };
    let meta_0 = MetadataUpdate {
        sequence: 0,
        at: 1501,
        on_end: false,
        step: None,
        after: None,
        ordinal: 0,
        change: MetadataChange::Title("First".to_owned()),
    };
    let meta_2 = MetadataUpdate {
        sequence: 2,
        at: 1510,
        on_end: true,
        step: None,
        after: Some("step-undef".to_owned()),
        ordinal: 1,
        change: MetadataChange::Subject(RunSubject::Thread {
            thread_id: "thr-9".to_owned(),
        }),
    };

    // Write everything in one database open, then drop and reopen.
    {
        let db = db_dir.open();
        let vs = version_source.clone();
        let ru = run_undef.clone();
        let rn = run_null.clone();
        let cu = call_undef.clone();
        let cn = call_null.clone();
        let cf = call_failed.clone();
        let cs = call_sleep.clone();
        let c0 = clock_none.clone();
        let c1 = clock_empty_after.clone();
        let c2 = clock_after_body.clone();
        let c3 = clock_after_on_end.clone();
        let m0 = meta_0.clone();
        let m1 = meta_1.clone();
        let m2 = meta_2.clone();
        db.write(move |tx| {
            tx.put_version(&vs)?;
            tx.put_run(&ru)?;
            tx.put_run(&rn)?;
            tx.put_call(&ru.id, &cu)?;
            tx.put_call(&ru.id, &cn)?;
            tx.put_call(&ru.id, &cf)?;
            tx.put_call(&ru.id, &cs)?;

            // Put the same `after: None` key twice to verify upsert replaces rather than duplicates.
            tx.put_clock_read(
                &ru.id,
                &ClockRead {
                    key: c0.key.clone(),
                    value: 0.99,
                },
            )?;
            tx.put_clock_read(&ru.id, &c0)?;
            tx.put_clock_read(&ru.id, &c1)?;
            tx.put_clock_read(&ru.id, &c2)?;
            tx.put_clock_read(&ru.id, &c3)?;

            // Insert out of sequence order to verify ascending sequence ordering.
            tx.put_metadata_update(&ru.id, &m1)?;
            tx.put_metadata_update(&ru.id, &m0)?;
            tx.put_metadata_update(&ru.id, &m2)?;

            // Pool FIFO queue: insert r2, r1, r3; update r2 to held (keeps front position!);
            // remove r3 (tail) and insert r4 (must land behind r1, never reusing r3's slot).
            tx.put_pool_place(&PoolPlace {
                pool: "repo:stead".to_owned(),
                run: RunId::new("run-undef"),
                call: "c1".to_owned(),
                held: false,
            })?;
            tx.put_pool_place(&PoolPlace {
                pool: "repo:stead".to_owned(),
                run: RunId::new("run-null"),
                call: "c1".to_owned(),
                held: false,
            })?;
            tx.put_pool_place(&PoolPlace {
                pool: "repo:stead".to_owned(),
                run: RunId::new("run-temp"),
                call: "c1".to_owned(),
                held: false,
            })?;
            tx.put_pool_place(&PoolPlace {
                pool: "repo:stead".to_owned(),
                run: RunId::new("run-undef"),
                call: "c1".to_owned(),
                held: true,
            })?;
            tx.remove_pool_place("repo:stead", &RunId::new("run-temp"), "c1")?;
            tx.put_pool_place(&PoolPlace {
                pool: "repo:stead".to_owned(),
                run: RunId::new("run-after"),
                call: "c1".to_owned(),
                held: false,
            })?;
            tx.put_pool_place(&PoolPlace {
                pool: "other".to_owned(),
                run: RunId::new("run-undef"),
                call: "c2".to_owned(),
                held: true,
            })?;

            // Concurrency FIFO queue: updating `held` preserves first-write position.
            tx.put_concurrency_place(&ConcurrencyPlace {
                workflow: "triage".to_owned(),
                run: RunId::new("run-undef"),
                held: false,
            })?;
            tx.put_concurrency_place(&ConcurrencyPlace {
                workflow: "triage".to_owned(),
                run: RunId::new("run-null"),
                held: false,
            })?;
            tx.put_concurrency_place(&ConcurrencyPlace {
                workflow: "triage".to_owned(),
                run: RunId::new("run-undef"),
                held: true,
            })?;

            // Store entries: literal prefix + live `Value::Null` + tombstone ABA retention.
            assert_eq!(tx.store_revision("never")?, 0);
            tx.remove_store_entry("never")?;
            assert_eq!(tx.store_revision("never")?, 0);

            tx.put_store_entry(&StoreEntry {
                key: "ns%_\\a".to_owned(),
                value: Value::Null,
                revision: 1,
                writer: Some(RunId::new("run-undef")),
                updated_at: 100,
            })?;
            tx.put_store_entry(&StoreEntry {
                key: "nsXX\\b".to_owned(),
                value: json!({ "ok": true }),
                revision: 1,
                writer: None,
                updated_at: 101,
            })?;
            tx.put_store_entry(&StoreEntry {
                key: "ns%_\\gone".to_owned(),
                value: json!("temp"),
                revision: 3,
                writer: Some(RunId::new("run-undef")),
                updated_at: 102,
            })?;
            tx.remove_store_entry("ns%_\\gone")?;

            // Timers: Call, Resume, Trigger (canonical text key).
            tx.put_timer(&Timer {
                target: TimerTarget::Trigger {
                    workflow: "triage".to_owned(),
                    trigger: "daily:09:00:mon,fri".to_owned(),
                },
                due_at: 3000,
            })?;
            tx.put_timer(&Timer {
                target: TimerTarget::Resume {
                    run: RunId::new("run-null"),
                },
                due_at: 2000,
            })?;
            tx.put_timer(&Timer {
                target: TimerTarget::Call {
                    run: RunId::new("run-undef"),
                    call: "nap".to_owned(),
                },
                due_at: 2000,
            })?;
            tx.put_timer(&Timer {
                target: TimerTarget::Trigger {
                    workflow: "triage".to_owned(),
                    trigger: "every:60000".to_owned(),
                },
                due_at: 5000,
            })?;

            // Deleted key receipt.
            tx.put_deleted_key_receipt(&DeletedKeyReceipt {
                workflow: "triage".to_owned(),
                key: "old/key".to_owned(),
                run_id: RunId::new("run-old"),
                deleted_at: 999,
            })?;
            Ok(())
        })
        .unwrap();
    }

    // Reopen and verify every single record and invariant.
    let db = db_dir.open();
    db.write(move |tx| {
        assert_eq!(tx.version(&version_source.version)?, Some(version_source));
        assert_eq!(tx.run(&run_undef.id)?, Some(run_undef.clone()));
        assert_eq!(tx.run(&run_null.id)?, Some(run_null.clone()));
        assert_eq!(
            tx.run_by_key("triage", "triage/100%_raw_key")?,
            Some(run_undef.clone())
        );
        assert_eq!(tx.run_by_key("other", "triage/100%_raw_key")?, None);

        // `None` vs `Some(Value::Null)` on Run.result.
        assert_eq!(tx.run(&run_undef.id)?.unwrap().result, None);
        assert_eq!(tx.run(&run_null.id)?.unwrap().result, Some(Value::Null));

        // Calls and `None` vs `Some(Value::Null)` on CallOutcome::Done.value.
        let mut calls = tx.calls(&run_undef.id)?;
        calls.sort_by(|a, b| a.name.cmp(&b.name));
        let mut expected_calls = vec![call_undef, call_null, call_failed, call_sleep];
        expected_calls.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(calls, expected_calls);

        // Clock reads: exact bit-for-bit f64 + `None` distinct from `Some("")`.
        let reads = tx.clock_reads(&run_undef.id)?;
        assert_eq!(reads.len(), 4);
        let found_none = reads
            .iter()
            .find(|r| r.key == clock_none.key)
            .expect("none after clock read");
        assert_eq!(found_none.value.to_bits(), exact_float.to_bits());
        assert!(reads.iter().any(|r| r.key == clock_empty_after.key));

        // `remove_clock_reads` removes both body and on_end reads for that `after`, leaving others.
        tx.remove_clock_reads(&run_undef.id, "step-undef")?;
        let remaining = tx.clock_reads(&run_undef.id)?;
        assert_eq!(remaining.len(), 2);
        assert!(
            remaining
                .iter()
                .all(|r| r.key.after.as_deref() != Some("step-undef"))
        );

        // Metadata updates ordered by sequence ascending.
        assert_eq!(
            tx.metadata_updates(&run_undef.id)?,
            vec![meta_0, meta_1, meta_2]
        );

        // Pool places in FIFO order, with updated `run-undef` still first.
        assert_eq!(
            tx.pool_places("repo:stead")?,
            vec![
                PoolPlace {
                    pool: "repo:stead".to_owned(),
                    run: RunId::new("run-undef"),
                    call: "c1".to_owned(),
                    held: true,
                },
                PoolPlace {
                    pool: "repo:stead".to_owned(),
                    run: RunId::new("run-null"),
                    call: "c1".to_owned(),
                    held: false,
                },
                PoolPlace {
                    pool: "repo:stead".to_owned(),
                    run: RunId::new("run-after"),
                    call: "c1".to_owned(),
                    held: false,
                },
            ]
        );
        assert_eq!(tx.run_pool_places(&run_undef.id)?.len(), 2);

        // Concurrency places in FIFO order.
        assert_eq!(
            tx.concurrency_places("triage")?,
            vec![
                ConcurrencyPlace {
                    workflow: "triage".to_owned(),
                    run: RunId::new("run-undef"),
                    held: true,
                },
                ConcurrencyPlace {
                    workflow: "triage".to_owned(),
                    run: RunId::new("run-null"),
                    held: false,
                },
            ]
        );

        // Store entries: literal prefix excludes `%`/`_` wildcard matches and deleted tombstones.
        let live_null = tx.store_entry("ns%_\\a")?.expect("live null entry");
        assert_eq!(live_null.value, Value::Null);
        assert_eq!(live_null.revision, 1);
        assert_eq!(live_null.writer, Some(RunId::new("run-undef")));
        assert_eq!(tx.store_entry("ns%_\\gone")?, None);
        assert_eq!(tx.store_revision("ns%_\\gone")?, 3);
        let prefixed = tx.store_entries("ns%_\\")?;
        assert_eq!(prefixed, vec![live_null]);
        let all = tx.store_entries("")?;
        assert_eq!(
            all.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(),
            vec!["ns%_\\a", "nsXX\\b"]
        );

        // Timers: ordered earliest-first, with Call < Resume < Trigger on ties.
        let due = tx.due_timers(3000)?;
        assert_eq!(
            due,
            vec![
                Timer {
                    target: TimerTarget::Call {
                        run: RunId::new("run-undef"),
                        call: "nap".to_owned(),
                    },
                    due_at: 2000,
                },
                Timer {
                    target: TimerTarget::Resume {
                        run: RunId::new("run-null"),
                    },
                    due_at: 2000,
                },
                Timer {
                    target: TimerTarget::Trigger {
                        workflow: "triage".to_owned(),
                        trigger: "daily:09:00:mon,fri".to_owned(),
                    },
                    due_at: 3000,
                },
            ]
        );

        // Deleted key receipt round-trips.
        assert_eq!(
            tx.deleted_key_receipt("triage", "old/key")?,
            Some(DeletedKeyReceipt {
                workflow: "triage".to_owned(),
                key: "old/key".to_owned(),
                run_id: RunId::new("run-old"),
                deleted_at: 999,
            })
        );

        // `remove_run` cleans up per-Run rows while preserving Trigger timers, receipts, and Store.
        tx.remove_run(&run_undef.id)?;
        assert_eq!(tx.run(&run_undef.id)?, None);
        assert!(tx.calls(&run_undef.id)?.is_empty());
        assert!(tx.clock_reads(&run_undef.id)?.is_empty());
        assert!(tx.metadata_updates(&run_undef.id)?.is_empty());
        assert!(tx.run_pool_places(&run_undef.id)?.is_empty());
        assert_eq!(
            tx.concurrency_places("triage")?,
            vec![ConcurrencyPlace {
                workflow: "triage".to_owned(),
                run: RunId::new("run-null"),
                held: false,
            }]
        );
        // Call timer for `run-undef` is gone; Resume for `run-null` and both Triggers remain.
        assert_eq!(tx.due_timers(i64::MAX)?.len(), 3);
        assert!(tx.store_entry("ns%_\\a")?.is_some());
        assert!(tx.deleted_key_receipt("triage", "old/key")?.is_some());
        Ok(())
    })
    .unwrap();
}

#[test]
fn list_runs_filters_orders_clamps_and_paginates_like_memory_store() {
    let db_dir = DbDir::new();
    let db = db_dir.open();

    db.write(|tx| {
        // r1: effective_started_at = 200 (started_at beats created_at)
        let mut r1 = sample_run("r1", "wf-a", Some("k/100%_a"), 100);
        r1.started_at = Some(200);
        r1.state = RunState::Skipped;
        r1.tags = vec!["alpha".to_owned(), "shared".to_owned()];
        r1.subject = Some(RunSubject::Url("https://example.com/1".to_owned()));
        tx.put_run(&r1)?;

        // r2: effective_started_at = 200 (tie with r1 -> id DESC puts r2 before r1)
        let mut r2 = sample_run("r2", "wf-a", Some("k/100XX_b"), 200);
        r2.state = RunState::Completed;
        r2.tags = vec!["shared".to_owned()];
        r2.subject = Some(RunSubject::Thread {
            thread_id: "thr-1".to_owned(),
        });
        tx.put_run(&r2)?;

        // r3: effective_started_at = 300, no key
        let mut r3 = sample_run("r3", "wf-b", None, 300);
        r3.state = RunState::Running;
        tx.put_run(&r3)?;

        // r4: effective_started_at = 150, different workflow
        let mut r4 = sample_run("r4", "wf-a", Some("k/100%_c"), 150);
        r4.state = RunState::Skipped;
        tx.put_run(&r4)?;

        Ok(())
    })
    .unwrap();

    db.write(|tx| {
        // Default ordering: newest first by COALESCE(started_at, created_at) DESC, id DESC; includes Skipped.
        let all = tx.list_runs(&RunsFilter::default())?;
        let ids: Vec<&str> = all.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["r3", "r2", "r1", "r4"]);

        // Literal `key_prefix`: `%` and `_` are NOT wildcards; excludes NULL keys.
        let literal = tx.list_runs(&RunsFilter {
            key_prefix: Some("k/100%_".to_owned()),
            ..Default::default()
        })?;
        assert_eq!(
            literal.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["r1", "r4"]
        );

        // Empty `key_prefix` matches all non-null keys and excludes NULL keys.
        let non_null_keys = tx.list_runs(&RunsFilter {
            key_prefix: Some(String::new()),
            ..Default::default()
        })?;
        assert_eq!(
            non_null_keys
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            vec!["r2", "r1", "r4"]
        );

        // Status, workflow, tag, subject filters.
        let skipped = tx.list_runs(&RunsFilter {
            workflow: Some("wf-a".to_owned()),
            status: Some(RunState::Skipped),
            ..Default::default()
        })?;
        assert_eq!(
            skipped.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["r1", "r4"]
        );

        let by_tag = tx.list_runs(&RunsFilter {
            tag: Some("alpha".to_owned()),
            ..Default::default()
        })?;
        assert_eq!(
            by_tag.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["r1"]
        );

        let by_thread_subject = tx.list_runs(&RunsFilter {
            subject: Some(RunSubject::Thread {
                thread_id: "thr-1".to_owned(),
            }),
            ..Default::default()
        })?;
        assert_eq!(
            by_thread_subject
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            vec!["r2"]
        );

        // `limit = Some(0)` clamps to 1.
        let clamped = tx.list_runs(&RunsFilter {
            limit: Some(0),
            ..Default::default()
        })?;
        assert_eq!(
            clamped.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["r3"]
        );

        // `before` cursor strictly after cursor's `(effective_started_at, id)`, even if cursor
        // itself doesn't match the active filter predicates.
        let after_r3_in_wfa = tx.list_runs(&RunsFilter {
            workflow: Some("wf-a".to_owned()),
            before: Some(RunId::new("r3")),
            limit: Some(2),
            ..Default::default()
        })?;
        assert_eq!(
            after_r3_in_wfa
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            vec!["r2", "r1"]
        );

        // Tie-breaker cursor: after `r2` (200, "r2") returns `r1` (200, "r1") then `r4` (150, "r4").
        let after_r2 = tx.list_runs(&RunsFilter {
            before: Some(RunId::new("r2")),
            ..Default::default()
        })?;
        assert_eq!(
            after_r2.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["r1", "r4"]
        );

        // Unknown `before` cursor returns empty.
        let unknown_cursor = tx.list_runs(&RunsFilter {
            before: Some(RunId::new("does-not-exist")),
            ..Default::default()
        })?;
        assert!(unknown_cursor.is_empty());

        Ok(())
    })
    .unwrap();
}

#[test]
fn journal_writes_commit_and_roll_back_atomically_with_thread_outbox_needs_you_and_index() {
    let db_dir = DbDir::new();
    let db = db_dir.open();
    let now = ts(START_MS);

    // 1. Failing transaction rolls back ALL five subsystems together.
    let err = db.write(move |tx| {
        tx.put_run(&sample_run(
            "run-rolled-back",
            "deploy",
            Some("k1"),
            START_MS,
        ))?;
        threads::create(tx, &sample_thread("thr-rolled-back"), now)?;
        outbox::push(
            tx,
            &ThreadId::new("thr-rolled-back"),
            &Command::prompt_text(CommandId::new("cmd-rb"), "hello"),
        )?;
        needs_you::create(
            tx,
            NewItem {
                id: "ny-rb".to_owned(),
                kind: Kind::new("workflow_ask"),
                owner: Owner::Run(ProtocolRunId::new("run-rolled-back")),
                content: Content {
                    title: "Approve?".to_owned(),
                    summary: None,
                    details: Map::new(),
                },
            },
            now,
        )?
        .unwrap();
        environment_index::upsert(
            tx,
            &IndexRecord {
                kind: "run".to_owned(),
                key: "run-rolled-back".to_owned(),
                value: json!({ "state": "running" }),
            },
            now,
        )?
        .unwrap();
        Err::<(), _>(rusqlite::Error::InvalidQuery)
    });
    assert!(err.is_err());

    db.read(|conn| {
        assert_eq!(workflows::run(conn, &RunId::new("run-rolled-back"))?, None);
        assert_eq!(threads::get(conn, &ThreadId::new("thr-rolled-back"))?, None);
        assert!(outbox::accepted(conn, &ThreadId::new("thr-rolled-back"))?.is_empty());
        assert_eq!(
            environment_index::get(conn, "run", "run-rolled-back")?,
            None
        );
        assert_eq!(
            environment_index::get(conn, needs_you::RECORD_KIND, "ny-rb")?,
            None
        );
        Ok(())
    })
    .unwrap();

    // 2. Succeeding transaction commits ALL five subsystems atomically and survives reopen.
    db.write(move |tx| {
        tx.put_run(&sample_run("run-atomic", "deploy", Some("k1"), START_MS))?;
        threads::create(tx, &sample_thread("thr-atomic"), now)?;
        outbox::push(
            tx,
            &ThreadId::new("thr-atomic"),
            &Command::prompt_text(CommandId::new("cmd-1"), "launch"),
        )?;
        needs_you::create(
            tx,
            NewItem {
                id: "ny-1".to_owned(),
                kind: Kind::new("workflow_ask"),
                owner: Owner::Run(ProtocolRunId::new("run-atomic")),
                content: Content {
                    title: "Proceed?".to_owned(),
                    summary: None,
                    details: Map::new(),
                },
            },
            now,
        )?
        .unwrap();
        environment_index::upsert(
            tx,
            &IndexRecord {
                kind: "run".to_owned(),
                key: "run-atomic".to_owned(),
                value: json!({ "state": "running" }),
            },
            now,
        )?
        .unwrap();
        Ok(())
    })
    .unwrap();
    drop(db);

    let reopened = db_dir.open();
    reopened
        .read(|conn| {
            assert!(workflows::run(conn, &RunId::new("run-atomic"))?.is_some());
            assert!(threads::get(conn, &ThreadId::new("thr-atomic"))?.is_some());
            assert_eq!(
                outbox::accepted(conn, &ThreadId::new("thr-atomic"))?.len(),
                1
            );
            assert!(environment_index::get(conn, needs_you::RECORD_KIND, "ny-1")?.is_some());
            assert!(environment_index::get(conn, "run", "run-atomic")?.is_some());
            Ok(())
        })
        .unwrap();
}

// ---------------------------------------------------------------------------
// `stead-engine` Runs against real SQLite `JournalStore` across database reopens
// ---------------------------------------------------------------------------

type ExecFuture = Pin<Box<dyn Future<Output = Result<ExecOutput, HostError>>>>;
type ExecScript = Box<dyn Fn(ExecRequest) -> ExecFuture>;

/// A `WorkflowHost` backed by Steady's real SQLite `Database` (`type Tx<'t> = WriteTx<'t>`),
/// running `Database::write` off the async thread via `spawn_blocking`.
struct SqliteHost {
    db: Arc<Database>,
    now: Cell<i64>,
    time_zone: RefCell<TimeZone>,
    random: Cell<u64>,
    sleepers: RefCell<Vec<Waker>>,
    workflows: RefCell<Arc<LoadedFolder>>,
    resume_after: RefCell<Vec<Duration>>,
    next_run: Cell<u32>,
    tx_count: Cell<u64>,
    woken: RefCell<Vec<RunId>>,
    exec: RefCell<ExecScript>,
    execs: RefCell<Vec<ExecRequest>>,
}

impl SqliteHost {
    fn new(db: Database, now: i64, folder: LoadedFolder) -> Self {
        Self {
            db: Arc::new(db),
            now: Cell::new(now),
            time_zone: RefCell::new(TimeZone::UTC),
            random: Cell::new(0),
            sleepers: RefCell::default(),
            workflows: RefCell::new(Arc::new(folder)),
            resume_after: RefCell::new(
                WorkflowsConfig::default()
                    .resume_after
                    .into_iter()
                    .map(|span| span.0)
                    .collect(),
            ),
            next_run: Cell::new(0),
            tx_count: Cell::new(0),
            woken: RefCell::default(),
            exec: RefCell::new(Box::new(|request| {
                let text = request.args.join(" ");
                Box::pin(async move {
                    Ok(ExecOutput {
                        code: Some(0),
                        stdout: text,
                        ..ExecOutput::default()
                    })
                })
            })),
            execs: RefCell::default(),
        }
    }

    fn advance(&self, by: Duration) {
        let millis = i64::try_from(by.as_millis()).expect("test duration fits i64");
        self.now.set(self.now.get() + millis);
        for waker in self.sleepers.take() {
            waker.wake();
        }
    }

    fn set_resume_after(&self, waits: Vec<Duration>) {
        *self.resume_after.borrow_mut() = waits;
    }

    fn take_woken(&self) -> Vec<RunId> {
        self.woken.take()
    }

    fn script_exec<F>(&self, script: impl Fn(ExecRequest) -> F + 'static)
    where
        F: Future<Output = Result<ExecOutput, HostError>> + 'static,
    {
        *self.exec.borrow_mut() = Box::new(move |request| Box::pin(script(request)));
    }

    fn execs(&self) -> Vec<ExecRequest> {
        self.execs.borrow().clone()
    }
}

impl WorkflowHost for SqliteHost {
    type JournalError = rusqlite::Error;
    type Tx<'t> = WriteTx<'t>;

    async fn transact<T: Send + 'static>(
        &self,
        work: impl for<'t> FnOnce(&mut WriteTx<'t>) -> Result<T, rusqlite::Error> + Send + 'static,
    ) -> Result<T, rusqlite::Error> {
        let db = Arc::clone(&self.db);
        let result = tokio::task::spawn_blocking(move || db.write(work))
            .await
            .expect("sqlite writer task did not panic");
        self.tx_count.set(self.tx_count.get() + 1);
        result
    }

    fn now(&self) -> i64 {
        self.now.get()
    }

    fn time_zone(&self) -> TimeZone {
        self.time_zone.borrow().clone()
    }

    async fn sleep_until(&self, due: i64) {
        poll_fn(|cx| {
            if self.now.get() >= due {
                return Poll::Ready(());
            }
            self.sleepers.borrow_mut().push(cx.waker().clone());
            Poll::Pending
        })
        .await;
    }

    fn random(&self) -> f64 {
        let state = self.random.get().wrapping_add(0x9e37_79b9_7f4a_7c15);
        self.random.set(state);
        let mut bits = state;
        bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        bits ^= bits >> 31;
        (bits >> 11) as f64 / (1_u64 << 53) as f64
    }

    fn workflows(&self) -> Arc<LoadedFolder> {
        Arc::clone(&self.workflows.borrow())
    }

    fn resume_after(&self) -> Vec<Duration> {
        self.resume_after.borrow().clone()
    }

    fn new_run_id(&self) -> RunId {
        let n = self.next_run.get() + 1;
        self.next_run.set(n);
        RunId::new(format!("auto-{n}"))
    }

    fn wake(&self, run: &RunId) {
        self.woken.borrow_mut().push(run.clone());
    }

    async fn stop_agents(&self, _run: &RunId) -> Result<(), HostError> {
        Ok(())
    }

    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput, HostError> {
        self.execs.borrow_mut().push(request.clone());
        let fut = (self.exec.borrow())(request);
        fut.await
    }
}

/// Drives `id` until `ready` observes the expected committed SQLite state, then drops the live
/// drive future so the caller can close and reopen the database or advance the clock.
async fn drive_until(
    host: &SqliteHost,
    engine: &Engine<SqliteHost>,
    id: &RunId,
    mut ready: impl FnMut(&rusqlite::Connection) -> rusqlite::Result<bool>,
) {
    let mut drive = pin!(engine.drive(id));
    poll_fn(|cx| {
        match drive.as_mut().poll(cx) {
            Poll::Ready(result) => panic!("expected Run `{id}` to keep waiting, got {result:?}"),
            Poll::Pending => {}
        }
        if host.db.read(&mut ready).unwrap() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}

/// Drives `id` until a durable `TimerTarget::Call` for `call` is committed in SQLite and the Run
/// is in `RunState::Waiting`.
async fn drive_until_call_timer(
    host: &SqliteHost,
    engine: &Engine<SqliteHost>,
    id: &RunId,
    call: &str,
) {
    let target = TimerTarget::Call {
        run: id.clone(),
        call: call.to_owned(),
    };
    drive_until(host, engine, id, move |conn| {
        let waiting = workflows::run(conn, id)?.is_some_and(|r| r.state == RunState::Waiting);
        let armed = workflows::due_timers(conn, i64::MAX)?
            .iter()
            .any(|t| t.target == target);
        Ok(waiting && armed)
    })
    .await;
}

/// Drives `id` until it is queued (unheld) in `pool` and in `RunState::Waiting`.
async fn drive_until_pool_queued(
    host: &SqliteHost,
    engine: &Engine<SqliteHost>,
    id: &RunId,
    pool: &str,
) {
    drive_until(host, engine, id, move |conn| {
        let waiting = workflows::run(conn, id)?.is_some_and(|r| r.state == RunState::Waiting);
        let queued = workflows::pool_places(conn, pool)?
            .iter()
            .any(|p| p.run == *id && !p.held);
        Ok(waiting && queued)
    })
    .await;
}

#[tokio::test]
async fn engine_atomic_step_store_and_start_commits_and_replays_across_reopen() {
    let db_dir = DbDir::new();
    let folder = load_folder_from_files(&[(
        "suite.ts",
        r#"import { workflow, step, sleep, exec, start, runs, store, title, tags, subject, s } from "stead";

const child = workflow("child", {
    payload: s.object({ from: s.string() }),
    returns: s.string(),
}, async (payload) => {
    return `child-of-${payload.from}`;
});

const parent = workflow("parent", {
    payload: s.object({ failFirst: s.boolean() }),
    returns: s.object({
        t0: s.number(),
        r0: s.number(),
        childId: s.string(),
        seenOwnStore: s.string(),
        seenOwnChild: s.boolean(),
        afterValue: s.string(),
    }),
    onEnd: async (_payload, end) => {
        await step("record-end", { returns: s.string() }, async () => {
            await store.entry("parent/ended", s.string()).set(end.outcome);
            return end.outcome;
        });
    },
}, async (payload, run) => {
    title("Parent workflow");
    tags(["m4", "sqlite"]);
    subject("https://github.com/soodoh/stead/issues/286");

    const t0 = Date.now();
    const r0 = Math.random();

    if (payload.failFirst) {
        await step("rollback-step", { returns: s.string() }, async () => {
            await store.entry("should-not-exist", s.string()).set("leaked");
            await start(child, { from: "rolled-back" }, { key: "child/rolled-back" });
            throw new Error("boom before commit");
        });
    }

    const stepResult = await step("commit-atomic", {
        returns: s.object({
            childId: s.string(),
            seenOwnStore: s.string(),
            seenOwnChild: s.boolean(),
            printed: s.string(),
        }),
    }, async () => {
        const entry = store.entry("job/state", s.string());
        await entry.set("written-atomically");
        const seenOwnStore = (await entry.get()) ?? "missing";
        const { runId: childId } = await start(child, { from: run.id }, { key: "child/k1" });
        const visible = await runs({ workflow: "child", keyPrefix: "child/" });
        const seenOwnChild = visible.some((r) => r.id === childId);
        const { stdout } = await exec("echo", ["ran-once"]);
        return { childId, seenOwnStore, seenOwnChild, printed: stdout };
    });

    await sleep("wait-for-reopen", "5m");

    const afterValue = await step("after-reopen", { returns: s.string() }, async () => {
        return (await store.entry("job/state", s.string()).get()) ?? "missing";
    });

    return {
        t0,
        r0,
        childId: stepResult.childId,
        seenOwnStore: stepResult.seenOwnStore,
        seenOwnChild: stepResult.seenOwnChild,
        afterValue,
    };
});

export default [parent, child];
"#,
    )])
    .await;

    // First verify that a failing Step commits NEITHER its Store write NOR its `start()`.
    let failed_id = RunId::new("parent-fail");
    {
        let host = Rc::new(SqliteHost::new(db_dir.open(), START_MS, folder.clone()));
        let engine = Engine::new(Rc::clone(&host));
        engine
            .start(NewRun {
                id: failed_id.clone(),
                workflow: "parent".to_owned(),
                key: Some("parent/fail".to_owned()),
                payload: json!({ "failFirst": true }),
                subject: None,
            })
            .await
            .unwrap();
        assert_eq!(engine.drive(&failed_id).await, Ok(RunState::Paused));
    }
    // Reopen DB and verify nothing from the failed Step committed.
    {
        let db = db_dir.open();
        db.read(|conn| {
            assert_eq!(workflows::store_entry(conn, "should-not-exist")?, None);
            assert_eq!(workflows::store_revision(conn, "should-not-exist")?, 0);
            assert_eq!(
                workflows::run_by_key(conn, "child", "child/rolled-back")?,
                None
            );
            Ok(())
        })
        .unwrap();
    }

    // Now run the succeeding Step + `sleep`, then drop Engine + Database and reopen.
    let parent_id = RunId::new("parent-1");
    let (clock_t0, clock_r0, child_id) = {
        let host = Rc::new(SqliteHost::new(db_dir.open(), START_MS, folder.clone()));
        let engine = Engine::new(Rc::clone(&host));
        engine
            .start(NewRun {
                id: parent_id.clone(),
                workflow: "parent".to_owned(),
                key: Some("parent/k1".to_owned()),
                payload: json!({ "failFirst": false }),
                subject: None,
            })
            .await
            .unwrap();

        drive_until_call_timer(&host, &engine, &parent_id, "wait-for-reopen").await;
        assert_eq!(host.execs().len(), 1);

        let child = host
            .db
            .read(|conn| workflows::run_by_key(conn, "child", "child/k1"))
            .unwrap()
            .expect("child Run committed atomically with Step");
        let reads = host
            .db
            .read(|conn| workflows::clock_reads(conn, &parent_id))
            .unwrap();
        let t0 = reads
            .iter()
            .find(|r| r.key.source == ClockSource::Now)
            .unwrap()
            .value;
        let r0 = reads
            .iter()
            .find(|r| r.key.source == ClockSource::Random)
            .unwrap()
            .value;
        (t0, r0, child.id)
    };

    // Reopen SQLite completely fresh (different random seed and later clock) and resume replay.
    let reopened_now = START_MS + 5 * 60_000;
    let host = Rc::new(SqliteHost::new(db_dir.open(), reopened_now, folder.clone()));
    host.random.set(999_999); // Different PRNG state: replay MUST use journaled `r0`!
    let engine = Engine::new(Rc::clone(&host));

    // Verify Store entry and child Run survived the reopen.
    let job_state = host
        .db
        .read(|conn| workflows::store_entry(conn, "job/state"))
        .unwrap()
        .expect("Store entry survived reopen");
    assert_eq!(job_state.value, json!("written-atomically"));
    assert_eq!(job_state.revision, 1);
    assert_eq!(job_state.writer, Some(parent_id.clone()));
    assert_eq!(job_state.updated_at, START_MS);

    // Driving parent replays from top, skips `commit-atomic` (zero execs!), finishes `sleep`,
    // runs `after-reopen`, and runs `onEnd`.
    assert_eq!(engine.drive(&parent_id).await, Ok(RunState::Completed));
    assert!(
        host.execs().is_empty(),
        "committed Step must not re-run after reopen"
    );

    let finished = host
        .db
        .read(|conn| workflows::run(conn, &parent_id))
        .unwrap()
        .unwrap();
    assert_eq!(finished.title.as_deref(), Some("Parent workflow"));
    assert_eq!(finished.tags, vec!["m4", "sqlite"]);
    assert_eq!(
        finished.subject,
        Some(RunSubject::Url(
            "https://github.com/soodoh/stead/issues/286".to_owned()
        ))
    );
    let result = finished.result.expect("completed result");
    assert_eq!(result["t0"].as_f64().unwrap().to_bits(), clock_t0.to_bits());
    assert_eq!(result["r0"].as_f64().unwrap().to_bits(), clock_r0.to_bits());
    assert_eq!(result["childId"], json!(child_id.as_str()));
    assert_eq!(result["seenOwnStore"], json!("written-atomically"));
    assert_eq!(result["seenOwnChild"], json!(true));
    assert_eq!(result["afterValue"], json!("written-atomically"));

    // Verify `onEnd` committed its Store entry, and drive the atomically-started child Run.
    let ended_entry = host
        .db
        .read(|conn| workflows::store_entry(conn, "parent/ended"))
        .unwrap()
        .unwrap();
    assert_eq!(ended_entry.value, json!("completed"));
    assert_eq!(ended_entry.revision, 1);

    assert_eq!(engine.drive(&child_id).await, Ok(RunState::Completed));
    let child_run = host
        .db
        .read(|conn| workflows::run(conn, &child_id))
        .unwrap()
        .unwrap();
    assert_eq!(child_run.result, Some(json!("child-of-parent-1")));
}

#[tokio::test]
async fn engine_store_revisions_and_delete_recreate_aba_protection_survive_reopen() {
    let db_dir = DbDir::new();
    let folder = load_folder_from_files(&[(
        "store_ops.ts",
        r#"import { workflow, step, sleep, exec, store, s } from "stead";

const lifecycle = workflow("store-lifecycle", {
    returns: s.number(),
}, async () => {
    await step("write-and-delete", {}, async () => {
        const entry = store.entry("k", s.number());
        await entry.set(10);      // rev 1
        await entry.update((v) => (v ?? 0) + 5); // rev 2
        await entry.delete();     // tombstoned at high_revision = 2
    });
    await sleep("reopen-gap", "1m");
    return await step("recreate", { returns: s.number() }, async () => {
        const entry = store.entry("k", s.number());
        await entry.set(20);      // must receive rev 3, never rev 1
        return (await entry.get()) ?? -1;
    });
});

const aba = workflow("store-aba", {
    returns: s.number(),
}, async () => {
    return await step("bump", { returns: s.number() }, async () => {
        const entry = store.entry("counter", s.number());
        const next = await entry.update((cur) => (cur ?? 0) + 1);
        await exec("gate", [String(next)]);
        return next;
    });
});

export default [lifecycle, aba];
"#,
    )])
    .await;

    // 1. Revision monotonically increases across delete + DB reopen + recreate.
    let run_id = RunId::new("store-1");
    {
        let host = Rc::new(SqliteHost::new(db_dir.open(), START_MS, folder.clone()));
        let engine = Engine::new(Rc::clone(&host));
        engine
            .start(NewRun {
                id: run_id.clone(),
                workflow: "store-lifecycle".to_owned(),
                key: None,
                payload: json!(null),
                subject: None,
            })
            .await
            .unwrap();
        drive_until_call_timer(&host, &engine, &run_id, "reopen-gap").await;
    }

    {
        let host = Rc::new(SqliteHost::new(
            db_dir.open(),
            START_MS + 60_000,
            folder.clone(),
        ));
        let engine = Engine::new(Rc::clone(&host));
        assert_eq!(
            host.db.read(|c| workflows::store_entry(c, "k")).unwrap(),
            None
        );
        assert_eq!(
            host.db.read(|c| workflows::store_revision(c, "k")).unwrap(),
            2
        );
        assert_eq!(engine.drive(&run_id).await, Ok(RunState::Completed));
        let recreated = host
            .db
            .read(|c| workflows::store_entry(c, "k"))
            .unwrap()
            .expect("recreated entry");
        assert_eq!(recreated.value, json!(20));
        assert_eq!(recreated.revision, 3);
    }

    // 2. ABA test: concurrent delete-and-recreate between `update()` read and Step commit forces
    // retry against the fresh value instead of silently overwriting rev 2.
    {
        let host = Rc::new(SqliteHost::new(db_dir.open(), START_MS, folder.clone()));
        // Seed `counter = 10` at revision 1.
        host.db
            .write(|tx| {
                tx.put_store_entry(&StoreEntry {
                    key: "counter".to_owned(),
                    value: json!(10),
                    revision: 1,
                    writer: None,
                    updated_at: START_MS,
                })
            })
            .unwrap();

        let db_for_exec = Arc::clone(&host.db);
        let injected = Rc::new(Cell::new(false));
        host.script_exec(move |req| {
            let db = Arc::clone(&db_for_exec);
            let injected = Rc::clone(&injected);
            async move {
                if !injected.replace(true) {
                    // Delete and recreate `counter` with a new value: tombstone ensures revision 2.
                    tokio::task::spawn_blocking(move || {
                        db.write(|tx| {
                            tx.remove_store_entry("counter")?;
                            let rev = tx.store_revision("counter")? + 1;
                            assert_eq!(rev, 2);
                            tx.put_store_entry(&StoreEntry {
                                key: "counter".to_owned(),
                                value: json!(50),
                                revision: rev,
                                writer: None,
                                updated_at: START_MS + 10,
                            })
                        })
                    })
                    .await
                    .unwrap()
                    .unwrap();
                }
                Ok(ExecOutput {
                    code: Some(0),
                    stdout: req.args.join(" "),
                    ..ExecOutput::default()
                })
            }
        });

        let engine = Engine::new(Rc::clone(&host));
        let aba_id = RunId::new("aba-1");
        engine
            .start(NewRun {
                id: aba_id.clone(),
                workflow: "store-aba".to_owned(),
                key: None,
                payload: json!(null),
                subject: None,
            })
            .await
            .unwrap();
        assert_eq!(engine.drive(&aba_id).await, Ok(RunState::Completed));
        let calls: Vec<Vec<String>> = host.execs().into_iter().map(|e| e.args).collect();
        assert_eq!(calls, vec![vec!["11".to_owned()], vec!["51".to_owned()]]);
    }

    // Reopen and verify the final committed value and revision.
    let db = db_dir.open();
    let final_counter = db
        .read(|c| workflows::store_entry(c, "counter"))
        .unwrap()
        .expect("counter entry");
    assert_eq!(final_counter.value, json!(51));
    assert_eq!(final_counter.revision, 3);
}

#[tokio::test]
async fn engine_deleted_key_receipts_survive_reopen_and_reject_reuse() {
    let db_dir = DbDir::new();
    let folder = load_folder_from_files(&[(
        "keys.ts",
        r#"import { workflow, step, start, DeletedKeyError, s } from "stead";

const worker = workflow("worker", {
    returns: s.string(),
}, async () => {
    return await step("work", { returns: s.string() }, async () => "done");
});

const other = workflow("other", {
    returns: s.string(),
}, async () => "other-done");

const caller = workflow("caller", {
    returns: s.object({ caught: s.boolean(), workflow: s.string(), key: s.string() }),
}, async () => {
    return await step("try-start-deleted", {
        returns: s.object({ caught: s.boolean(), workflow: s.string(), key: s.string() }),
    }, async () => {
        try {
            await start(worker, null, { key: "issue#42" });
            return { caught: false, workflow: "", key: "" };
        } catch (err) {
            if (err instanceof DeletedKeyError) {
                return { caught: true, workflow: err.workflow, key: err.key };
            }
            throw err;
        }
    });
});

export default [worker, other, caller];
"#,
    )])
    .await;

    let run_id = RunId::new("worker-1");
    {
        let host = Rc::new(SqliteHost::new(db_dir.open(), START_MS, folder.clone()));
        let engine = Engine::new(Rc::clone(&host));
        let started = engine
            .start(NewRun {
                id: run_id.clone(),
                workflow: "worker".to_owned(),
                key: Some("issue#42".to_owned()),
                payload: json!(null),
                subject: None,
            })
            .await
            .unwrap();
        assert_eq!(started, run_id);
        assert_eq!(engine.drive(&run_id).await, Ok(RunState::Completed));

        // Duplicate start on a finished Run returns the existing Run's id.
        let deduped = engine
            .start(NewRun {
                id: RunId::new("worker-dup"),
                workflow: "worker".to_owned(),
                key: Some("issue#42".to_owned()),
                payload: json!(null),
                subject: None,
            })
            .await
            .unwrap();
        assert_eq!(deduped, run_id);

        // Delete the finished Run (persists receipt + removes Run and journal rows atomically).
        engine.delete_run(&run_id).await.unwrap();
    }

    // Reopen SQLite and verify the receipt survived and blocks reuse from both Rust and JS.
    let host = Rc::new(SqliteHost::new(db_dir.open(), START_MS + 1000, folder));
    let engine = Engine::new(Rc::clone(&host));

    assert_eq!(host.db.read(|c| workflows::run(c, &run_id)).unwrap(), None);
    assert!(
        host.db
            .read(|c| workflows::calls(c, &run_id))
            .unwrap()
            .is_empty()
    );
    let receipt = host
        .db
        .read(|c| workflows::deleted_key_receipt(c, "worker", "issue#42"))
        .unwrap()
        .expect("deleted key receipt survived reopen");
    assert_eq!(receipt.run_id, run_id);

    let err = engine
        .start(NewRun {
            id: RunId::new("worker-2"),
            workflow: "worker".to_owned(),
            key: Some("issue#42".to_owned()),
            payload: json!(null),
            subject: None,
        })
        .await
        .unwrap_err();
    assert_eq!(
        err,
        RunError::DeletedKey {
            workflow: "worker".to_owned(),
            key: "issue#42".to_owned(),
        }
    );

    // A workflow Step calling `start` on the deleted key receives `DeletedKeyError`.
    let caller_id = RunId::new("caller-1");
    engine
        .start(NewRun {
            id: caller_id.clone(),
            workflow: "caller".to_owned(),
            key: None,
            payload: json!(null),
            subject: None,
        })
        .await
        .unwrap();
    assert_eq!(engine.drive(&caller_id).await, Ok(RunState::Completed));
    let caller_run = host
        .db
        .read(|c| workflows::run(c, &caller_id))
        .unwrap()
        .unwrap();
    assert_eq!(
        caller_run.result,
        Some(json!({ "caught": true, "workflow": "worker", "key": "issue#42" }))
    );

    // Another workflow can still use the same key string.
    let other_id = RunId::new("other-1");
    assert_eq!(
        engine
            .start(NewRun {
                id: other_id.clone(),
                workflow: "other".to_owned(),
                key: Some("issue#42".to_owned()),
                payload: json!(null),
                subject: None,
            })
            .await,
        Ok(other_id.clone())
    );
    assert_eq!(engine.drive(&other_id).await, Ok(RunState::Completed));
}

#[tokio::test]
async fn engine_pool_and_concurrency_fifo_queues_survive_reopen() {
    let db_dir = DbDir::new();
    let folder = load_folder_from_files(&[(
        "queues.ts",
        r#"import { workflow, step, sleep, within, store, s } from "stead";

const pooled = workflow("pooled", {
    payload: s.string(),
    returns: s.string(),
}, async (label) => {
    return await within("repo:stead", { limit: 1 }, async () => {
        await step("record-enter", {}, async () => {
            await store.entry("pool/order", s.array(s.string())).update((cur) => [...(cur ?? []), label]);
        });
        await sleep("hold-pool", "1m");
        return label;
    });
});

const capped = workflow("capped", {
    concurrency: 1,
    payload: s.string(),
    returns: s.string(),
}, async (label) => {
    await step("record-start", {}, async () => {
        await store.entry("concurrency/order", s.array(s.string())).update((cur) => [...(cur ?? []), label]);
    });
    await sleep("hold-slot", "1m");
    return label;
});

export default [pooled, capped];
"#,
    )])
    .await;

    let p1 = RunId::new("p1");
    let p2 = RunId::new("p2");
    let p3 = RunId::new("p3");
    let c1 = RunId::new("c1");
    let c2 = RunId::new("c2");
    let c3 = RunId::new("c3");

    // Start all 3 pooled Runs and all 3 concurrency-capped Runs, let r1 hold and r2/r3 queue.
    {
        let host = Rc::new(SqliteHost::new(db_dir.open(), START_MS, folder.clone()));
        let engine = Engine::new(Rc::clone(&host));
        for (id, label) in [(&p1, "first"), (&p2, "second"), (&p3, "third")] {
            engine
                .start(NewRun {
                    id: id.clone(),
                    workflow: "pooled".to_owned(),
                    key: None,
                    payload: json!(label),
                    subject: None,
                })
                .await
                .unwrap();
        }
        drive_until_call_timer(&host, &engine, &p1, "hold-pool").await;
        drive_until_pool_queued(&host, &engine, &p2, "repo:stead").await;
        drive_until_pool_queued(&host, &engine, &p3, "repo:stead").await;

        for (id, label) in [(&c1, "c-first"), (&c2, "c-second"), (&c3, "c-third")] {
            engine
                .start(NewRun {
                    id: id.clone(),
                    workflow: "capped".to_owned(),
                    key: None,
                    payload: json!(label),
                    subject: None,
                })
                .await
                .unwrap();
        }
        drive_until_call_timer(&host, &engine, &c1, "hold-slot").await;
    }

    // Reopen SQLite and verify queues survived in strict FIFO order and drain in exact FIFO order.
    let host = Rc::new(SqliteHost::new(
        db_dir.open(),
        START_MS + 60_000,
        folder.clone(),
    ));
    let engine = Engine::new(Rc::clone(&host));

    let places = host
        .db
        .read(|c| workflows::pool_places(c, "repo:stead"))
        .unwrap();
    assert_eq!(
        places
            .iter()
            .map(|p| (p.run.as_str(), p.held))
            .collect::<Vec<_>>(),
        vec![("p1", true), ("p2", false), ("p3", false)]
    );
    let c_places = host
        .db
        .read(|c| workflows::concurrency_places(c, "capped"))
        .unwrap();
    assert_eq!(
        c_places
            .iter()
            .map(|p| (p.run.as_str(), p.held))
            .collect::<Vec<_>>(),
        vec![("c1", true), ("c2", false), ("c3", false)]
    );

    // Finish p1 -> wakes p2 (NOT p3!). Driving p3 while p2 is still queued ahead of it must keep
    // p3 unheld and waiting in FIFO order.
    assert_eq!(engine.drive(&p1).await, Ok(RunState::Completed));
    assert_eq!(host.take_woken(), vec![p2.clone()]);
    let before_p3 = host.tx_count.get();
    drive_until(&host, &engine, &p3, |_| {
        Ok(host.tx_count.get() >= before_p3 + 2)
    })
    .await;
    assert_eq!(
        host.db
            .read(|c| workflows::pool_places(c, "repo:stead"))
            .unwrap()
            .iter()
            .map(|p| (p.run.as_str(), p.held))
            .collect::<Vec<_>>(),
        vec![("p2", false), ("p3", false)]
    );
    drive_until_call_timer(&host, &engine, &p2, "hold-pool").await;
    // Acquiring wakes the next waiter once so it could check a higher caller-supplied `limit`.
    assert_eq!(host.take_woken(), vec![p3.clone()]);
    host.advance(Duration::from_secs(60));
    assert_eq!(engine.drive(&p2).await, Ok(RunState::Completed));
    assert_eq!(host.take_woken(), vec![p3.clone()]);
    drive_until_call_timer(&host, &engine, &p3, "hold-pool").await;
    host.advance(Duration::from_secs(60));
    assert_eq!(engine.drive(&p3).await, Ok(RunState::Completed));

    // Finish c1 -> wakes c2, then c2 finishes -> wakes c3.
    assert_eq!(engine.drive(&c1).await, Ok(RunState::Completed));
    assert_eq!(host.take_woken(), vec![c2.clone()]);
    drive_until_call_timer(&host, &engine, &c2, "hold-slot").await;
    assert_eq!(host.take_woken(), vec![c3.clone()]);
    host.advance(Duration::from_secs(60));
    assert_eq!(engine.drive(&c2).await, Ok(RunState::Completed));
    assert_eq!(host.take_woken(), vec![c3.clone()]);
    drive_until_call_timer(&host, &engine, &c3, "hold-slot").await;
    host.advance(Duration::from_secs(60));
    assert_eq!(engine.drive(&c3).await, Ok(RunState::Completed));

    let pool_order = host
        .db
        .read(|c| workflows::store_entry(c, "pool/order"))
        .unwrap()
        .unwrap();
    assert_eq!(pool_order.value, json!(["first", "second", "third"]));
    let concurrency_order = host
        .db
        .read(|c| workflows::store_entry(c, "concurrency/order"))
        .unwrap()
        .unwrap();
    assert_eq!(
        concurrency_order.value,
        json!(["c-first", "c-second", "c-third"])
    );
}

#[tokio::test]
async fn engine_timers_resume_after_settings_and_triggers_survive_reopen() {
    let db_dir = DbDir::new();
    let folder = load_folder_from_files(&[(
        "timers.ts",
        r#"import { workflow, step, exec, every, daily, s } from "stead";

const flaky = workflow("flaky", {
    returns: s.string(),
}, async () => {
    return await step("try-once", { returns: s.string() }, async () => {
        const res = await exec("probe", []);
        if (res.code !== 0) {
            throw new Error(res.stderr || "failed");
        }
        return res.stdout;
    });
});

const poller = workflow("poller", {
    payload: s.object({ scheduledAt: s.string() }),
    triggers: [
        every("1m"),
        daily("09:00", { weekdays: ["mon", "fri"] }),
    ],
    returns: s.string(),
}, async (payload) => payload.scheduledAt);

export default [flaky, poller];
"#,
    )])
    .await;

    // Load custom `workflows.resume_after` from `steady.toml` via `settings::registry()`.
    let settings = settings_registry()
        .load(
            "[workflows]\nresume_after = [\"2m\", \"10m\"]\n",
            &BTreeSet::new(),
        )
        .unwrap();
    let configured_waits: Vec<Duration> = settings
        .get::<WorkflowsConfig>()
        .resume_after
        .iter()
        .map(|span| span.0)
        .collect();

    let flaky_id = RunId::new("flaky-1");
    {
        let host = Rc::new(SqliteHost::new(db_dir.open(), START_MS, folder.clone()));
        host.set_resume_after(configured_waits.clone());
        host.script_exec(|_| async {
            Ok(ExecOutput {
                code: Some(1),
                stderr: "transient outage".to_owned(),
                ..ExecOutput::default()
            })
        });
        let engine = Engine::new(Rc::clone(&host));

        // Arm both `every("1m")` and `daily("09:00", { weekdays: ["mon", "fri"] })` Triggers.
        engine.sync_triggers(true).await.unwrap();

        // Start and pause `flaky` so it schedules a `TimerTarget::Resume` at `START_MS + 2m`.
        engine
            .start(NewRun {
                id: flaky_id.clone(),
                workflow: "flaky".to_owned(),
                key: None,
                payload: json!(null),
                subject: None,
            })
            .await
            .unwrap();
        assert_eq!(engine.drive(&flaky_id).await, Ok(RunState::Paused));
    }

    // Reopen SQLite at `START_MS + 2m`: both `every:60000` Trigger and `flaky` Resume are due!
    let host = Rc::new(SqliteHost::new(
        db_dir.open(),
        START_MS + 120_000,
        folder.clone(),
    ));
    host.set_resume_after(configured_waits);
    host.script_exec(|_| async {
        Ok(ExecOutput {
            code: Some(0),
            stdout: "recovered".to_owned(),
            ..ExecOutput::default()
        })
    });
    let engine = Engine::new(Rc::clone(&host));

    let due = host
        .db
        .read(|c| workflows::due_timers(c, START_MS + 120_000))
        .unwrap();
    assert_eq!(
        due,
        vec![
            Timer {
                target: TimerTarget::Trigger {
                    workflow: "poller".to_owned(),
                    trigger: "every:60000".to_owned(),
                },
                due_at: START_MS + 60_000,
            },
            Timer {
                target: TimerTarget::Resume {
                    run: flaky_id.clone(),
                },
                due_at: START_MS + 120_000,
            },
        ]
    );
    // The `daily:09:00:mon,fri` Trigger timer also survived reopen in SQLite.
    let all_timers = host
        .db
        .read(|c| workflows::due_timers(c, i64::MAX))
        .unwrap();
    assert!(all_timers.iter().any(|t| {
        t.target
            == TimerTarget::Trigger {
                workflow: "poller".to_owned(),
                trigger: "daily:09:00:mon,fri".to_owned(),
            }
    }));

    // Fire the due Trigger once (missed slots during downtime collapse to one fire) and drive it.
    let triggered = engine.fire_due_triggers(true).await.unwrap();
    assert_eq!(triggered.len(), 1);
    assert_eq!(engine.drive(&triggered[0]).await, Ok(RunState::Completed));
    // Calling `fire_due_triggers` again at the same timestamp does not re-fire.
    assert!(engine.fire_due_triggers(true).await.unwrap().is_empty());

    // Resume `flaky` now that its `resume_after` timer is due -> succeeds on retry and clears timer.
    assert_eq!(engine.drive(&flaky_id).await, Ok(RunState::Completed));
    let completed = host
        .db
        .read(|c| workflows::run(c, &flaky_id))
        .unwrap()
        .unwrap();
    assert_eq!(completed.result, Some(json!("recovered")));
    assert_eq!(completed.resumes, 0);
    assert!(
        host.db
            .read(|c| workflows::due_timers(c, START_MS + 120_000))
            .unwrap()
            .is_empty()
    );
}
