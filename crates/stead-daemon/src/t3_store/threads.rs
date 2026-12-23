//! The store's threads, from T3's projections of them. Only the columns and payload fields
//! named here are read.

use std::collections::HashMap;
use std::path::PathBuf;

use rusqlite::{Connection, Row};

use super::{
    Harness, NativeSession, Problems, ProviderInstance, PullRequest, T3Project, T3Thread, Worktree,
    count,
};

/// Every thread that isn't deleted, oldest first.
pub(super) fn read(
    store: &Connection,
    instances: &[ProviderInstance],
    problems: &mut Problems,
) -> rusqlite::Result<Vec<T3Thread>> {
    let projects = projects(store)?;
    let workflow_runs = workflow_runs(store)?;
    let mut sessions = sessions(store, instances, problems)?;
    let mut pull_requests = pull_requests(store, problems)?;
    let provider_thread_owners = provider_thread_owners(store)?;

    // A payload that isn't JSON reads as an empty one, so the thread's columns still count.
    let mut statement = store.prepare(
        "WITH thread AS (
             SELECT thread_id, project_id, title, created_at, archived_at,
                    json_valid(payload_json) AS valid,
                    CASE WHEN json_valid(payload_json) THEN payload_json ELSE '{}' END AS payload
             FROM orchestration_v2_projection_threads
             WHERE deleted_at IS NULL
         )
         SELECT thread_id, project_id, title, valid,
                json_extract(payload, '$.worktreePath') AS worktree_path,
                json_extract(payload, '$.branch') AS branch,
                json_extract(payload, '$.pinnedAt') IS NOT NULL AS pinned,
                archived_at IS NOT NULL
                    OR json_extract(payload, '$.settledOverride') IS 'settled' AS archived,
                json_extract(payload, '$.lineage.relationshipToParent') AS relationship,
                json_extract(payload, '$.lineage.parentThreadId') AS parent,
                json_extract(payload, '$.forkedFrom.type') AS fork_type,
                json_extract(payload, '$.forkedFrom.threadId') AS fork_thread,
                json_extract(payload, '$.forkedFrom.providerThreadId') AS fork_provider_thread,
                json_extract(payload, '$.workflowRun.runId') AS run_id
         FROM thread
         ORDER BY created_at, thread_id",
    )?;
    let mut rows = statement.query([])?;
    let mut threads = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get("thread_id")?;
        if !row.get::<_, bool>("valid")? {
            count(problems, "a thread's payload is not JSON");
        }
        let project = projects.get(&row.get::<_, String>("project_id")?).cloned();
        if project.is_none() {
            count(problems, "a thread's Project is missing");
        }
        let worktree = match row.get::<_, Option<String>>("worktree_path")? {
            Some(path) => Some(Worktree {
                path: PathBuf::from(path),
                branch: row.get("branch")?,
            }),
            None => None,
        };
        let subagent_of = match row.get::<_, Option<String>>("relationship")?.as_deref() {
            Some("subagent") => row.get("parent")?,
            _ => None,
        };
        let workflow_run_ended = row.get::<_, Option<String>>("run_id")?.map(|run| {
            workflow_runs.get(&run).copied().unwrap_or_else(|| {
                count(problems, "a thread's workflow Run is missing");
                false
            })
        });
        threads.push(T3Thread {
            title: row.get("title")?,
            project,
            worktree,
            pinned: row.get("pinned")?,
            archived: row.get("archived")?,
            pull_requests: pull_requests.remove(&id).unwrap_or_default(),
            sessions: sessions.remove(&id).unwrap_or_default(),
            subagent_of,
            forked_from: forked_from(row, &provider_thread_owners, problems)?,
            workflow_run_ended,
            id,
        });
    }
    Ok(threads)
}

/// The thread a thread was forked from. T3 also sets `forkedFrom` on a Subagent thread, to the
/// node that spawned it, which is not a Fork.
fn forked_from(
    row: &Row<'_>,
    provider_thread_owners: &HashMap<String, String>,
    problems: &mut Problems,
) -> rusqlite::Result<Option<String>> {
    let from = match row.get::<_, Option<String>>("fork_type")?.as_deref() {
        None | Some("node") => return Ok(None),
        Some("run") => row.get("fork_thread")?,
        Some("provider_thread") => row
            .get::<_, Option<String>>("fork_provider_thread")?
            .and_then(|id| provider_thread_owners.get(&id).cloned()),
        Some(_) => None,
    };
    if from.is_none() {
        count(problems, "a thread's `forkedFrom` names no known thread");
    }
    Ok(from)
}

fn projects(store: &Connection) -> rusqlite::Result<HashMap<String, T3Project>> {
    store
        .prepare("SELECT project_id, title, workspace_root FROM projection_projects")?
        .query_map([], |row| {
            let project = T3Project {
                title: row.get(1)?,
                root: PathBuf::from(row.get::<_, String>(2)?),
            };
            Ok((row.get(0)?, project))
        })?
        .collect()
}

/// Whether each workflow Run has ended.
fn workflow_runs(store: &Connection) -> rusqlite::Result<HashMap<String, bool>> {
    store
        .prepare("SELECT run_id, ended_at IS NOT NULL FROM workflow_runs")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect()
}

/// Each thread's native sessions, in the order it first ran them. T3 can have a second record
/// for a session, which never ran, so each session is listed once.
fn sessions(
    store: &Connection,
    instances: &[ProviderInstance],
    problems: &mut Problems,
) -> rusqlite::Result<HashMap<String, Vec<NativeSession>>> {
    let mut statement = store.prepare(
        "WITH provider_thread AS (
             SELECT provider_thread_id, thread_id, driver, provider_instance_id,
                    first_run_ordinal,
                    CASE WHEN json_valid(payload_json) THEN payload_json ELSE '{}' END AS payload
             FROM orchestration_v2_projection_provider_threads
         )
         SELECT thread_id, driver, provider_instance_id,
                json_extract(payload, '$.nativeThreadRef.nativeId')
         FROM provider_thread
         ORDER BY first_run_ordinal IS NULL, first_run_ordinal,
                  json_extract(payload, '$.createdAt'), provider_thread_id",
    )?;
    let mut rows = statement.query([])?;
    let mut sessions: HashMap<String, Vec<NativeSession>> = HashMap::new();
    while let Some(row) = rows.next()? {
        // A provider thread with no native id has no session yet.
        let Some(native_id) = row.get::<_, Option<String>>(3)? else {
            continue;
        };
        let (Some(thread), Some(provider), Some(instance)) = (
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
        ) else {
            count(
                problems,
                "a native session lacks a thread, driver or instance",
            );
            continue;
        };
        let of_thread = sessions.entry(thread).or_default();
        if of_thread
            .iter()
            .any(|known| known.provider == provider && known.native_id == native_id)
        {
            continue;
        }
        // Only its instance says which Harness an ACP session belongs to.
        let harness = Harness::of_driver(&provider).or_else(|| {
            instances
                .iter()
                .find(|known| known.id == instance)
                .map(|known| known.harness)
        });
        of_thread.push(NativeSession {
            harness,
            provider,
            instance,
            native_id,
        });
    }
    Ok(sessions)
}

/// The thread each provider thread belongs to.
fn provider_thread_owners(store: &Connection) -> rusqlite::Result<HashMap<String, String>> {
    store
        .prepare(
            "SELECT provider_thread_id, thread_id
             FROM orchestration_v2_projection_provider_threads
             WHERE thread_id IS NOT NULL",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect()
}

/// Each thread's linked PRs, in the order T3 keeps them.
fn pull_requests(
    store: &Connection,
    problems: &mut Problems,
) -> rusqlite::Result<HashMap<String, Vec<PullRequest>>> {
    let mut statement = store.prepare(
        "SELECT thread_id,
                json_extract(link.value, '$.host'),
                json_extract(link.value, '$.repository'),
                json_extract(link.value, '$.number'),
                json_extract(link.value, '$.url')
         FROM orchestration_v2_projection_threads AS thread,
              json_each(
                  CASE WHEN json_valid(thread.payload_json) THEN thread.payload_json ELSE '{}' END,
                  '$.pullRequests'
              ) AS link
         WHERE thread.deleted_at IS NULL AND link.type = 'object'
         ORDER BY thread_id, link.key",
    )?;
    let mut rows = statement.query([])?;
    let mut links: HashMap<String, Vec<PullRequest>> = HashMap::new();
    while let Some(row) = rows.next()? {
        let link = (|| {
            Some(PullRequest {
                host: row.get(1).ok()?,
                repository: row.get(2).ok()?,
                number: u64::try_from(row.get::<_, i64>(3).ok()?).ok()?,
                url: row.get(4).ok()?,
            })
        })();
        match link {
            Some(link) => links.entry(row.get(0)?).or_default().push(link),
            None => count(
                problems,
                "a PR link lacks a host, repository, number or URL",
            ),
        }
    }
    Ok(links)
}
