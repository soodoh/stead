//! The Projects' table: each Project's metadata and its Environment index record.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Row, params};
use stead_protocol::Timestamp;
use stead_protocol::environment_index::IndexRecord;
use stead_protocol::git_status::GIT_STATUS_RECORD_KIND;
use stead_protocol::project::{PROJECT_RECORD_KIND, Project, ProjectId, ProjectTrustDecision};

use super::{WriteTx, checkpoints, environment_index, open_items, terminals, threads, worktrees};
use crate::profile::Profiles;

/// Selects the columns that [`decode`] reads.
macro_rules! select {
    ($rest:literal) => {
        concat!(
            "SELECT id, path, title, found_by_root, missing, remote_url FROM projects ",
            $rest
        )
    };
}

/// Whether [`update_presence`] keeps a Project's stored remote URL or replaces it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteUpdate<'a> {
    /// Leave the stored remote URL unchanged.
    Keep,
    /// Replace the stored remote URL with this normalised value (or clear it when `None`).
    Replace(Option<&'a str>),
}

/// Adds a Project and publishes its Environment index record. Fails when a Project with the same
/// id or repository path already exists.
pub fn create(tx: &mut WriteTx<'_>, project: &Project, now: Timestamp) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO projects (id, path, title, found_by_root, missing, remote_url)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        project.id.as_str(),
        project.path,
        project.title,
        project.found_by_root,
        project.missing,
        project.remote_url,
    ])?;
    publish_record(tx, project, now)?;
    open_items::init_project(tx, &project.id, now)?;
    paths_changed(tx)?;
    Ok(())
}

/// Every Project, in the order they were added in.
pub fn all(connection: &Connection) -> rusqlite::Result<Vec<Project>> {
    connection
        .prepare_cached(select!("ORDER BY position"))?
        .query_map([], decode)?
        .collect()
}

/// The repository paths of every Project.
pub fn paths(connection: &Connection) -> rusqlite::Result<BTreeSet<String>> {
    connection
        .prepare_cached("SELECT path FROM projects")?
        .query_map([], |row| row.get(0))?
        .collect()
}

/// Has the settings hear of the Projects' paths as they are now, and wakes the git status monitor.
fn paths_changed(tx: &mut WriteTx<'_>) -> rusqlite::Result<()> {
    let all = paths(tx)?;
    tx.projects_changed(all);
    tx.git_targets_changed();
    Ok(())
}

/// The Project with this id, if there is one.
pub fn get(connection: &Connection, project_id: &ProjectId) -> rusqlite::Result<Option<Project>> {
    connection
        .prepare_cached(select!("WHERE id = ?1"))?
        .query_row([project_id.as_str()], decode)
        .optional()
}

/// The Project whose repository is at `path`, if there is one.
pub fn by_path(connection: &Connection, path: &str) -> rusqlite::Result<Option<Project>> {
    connection
        .prepare_cached(select!("WHERE path = ?1"))?
        .query_row([path], decode)
        .optional()
}

/// Stead's stored pi project-trust decision for `project_id`, if one has been saved.
pub fn pi_trust(
    connection: &Connection,
    project_id: &ProjectId,
) -> rusqlite::Result<Option<ProjectTrustDecision>> {
    let stored: Option<Option<bool>> = connection
        .prepare_cached("SELECT pi_trust FROM projects WHERE id = ?1")?
        .query_row([project_id.as_str()], |row| row.get(0))
        .optional()?;
    Ok(stored.flatten().map(ProjectTrustDecision::from_trusted))
}

/// Stores or clears Stead's pi project-trust decision for `project_id`. Returns whether the
/// Project exists.
pub fn set_pi_trust(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    decision: Option<ProjectTrustDecision>,
) -> rusqlite::Result<bool> {
    let updated = tx
        .prepare_cached("UPDATE projects SET pi_trust = ?2 WHERE id = ?1")?
        .execute(params![
            project_id.as_str(),
            decision.map(ProjectTrustDecision::is_trusted),
        ])?;
    Ok(updated > 0)
}

/// Updates a Project's title and publishes its Environment index record. Returns `None` when
/// there is no such Project.
pub fn rename(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    title: Option<&str>,
    now: Timestamp,
) -> rusqlite::Result<Option<Project>> {
    let updated = tx
        .prepare_cached("UPDATE projects SET title = ?2 WHERE id = ?1")?
        .execute(params![project_id.as_str(), title])?;
    if updated == 0 {
        return Ok(None);
    }
    let project = get(tx, project_id)?.expect("just updated");
    publish_record(tx, &project, now)?;
    Ok(Some(project))
}

/// Updates a Project's repository path, marks it present, updates its normalised remote URL, and
/// publishes its Environment index record. Returns `None` when there is no such Project.
pub fn set_path(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    path: &str,
    remote_url: Option<&str>,
    now: Timestamp,
) -> rusqlite::Result<Option<Project>> {
    let Some(before) = get(tx, project_id)? else {
        return Ok(None);
    };
    worktrees::move_repo(tx, &before.path, path)?;
    checkpoints::move_repo(tx, &before.path, path)?;
    tx.prepare_cached("UPDATE projects SET path = ?2, missing = 0, remote_url = ?3 WHERE id = ?1")?
        .execute(params![project_id.as_str(), path, remote_url])?;
    let project = get(tx, project_id)?.expect("just updated");
    publish_record(tx, &project, now)?;
    paths_changed(tx)?;
    Ok(Some(project))
}

/// Updates a Project's missing state (and optionally its remote URL) when its path is still
/// `expected_path`. Publishes the updated Environment index record if anything changed.
pub fn update_presence(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    expected_path: &str,
    missing: bool,
    remote_url: RemoteUpdate<'_>,
    now: Timestamp,
) -> rusqlite::Result<Option<Project>> {
    let Some(current) = get(tx, project_id)? else {
        return Ok(None);
    };
    if current.path != expected_path {
        return Ok(None);
    }
    let next_remote = match remote_url {
        RemoteUpdate::Replace(url) => url.map(str::to_owned),
        RemoteUpdate::Keep => current.remote_url.clone(),
    };
    if current.missing != missing || current.remote_url != next_remote {
        tx.prepare_cached("UPDATE projects SET missing = ?2, remote_url = ?3 WHERE id = ?1")?
            .execute(params![project_id.as_str(), missing, next_remote])?;
        if current.missing != missing {
            tx.git_targets_changed();
        }
    }
    let project = get(tx, project_id)?.expect("just verified");
    publish_record(tx, &project, now)?;
    Ok(Some(project))
}

/// Removes a Project from the database and the Environment index, unlinking any Threads that
/// belonged to it and republishing their `thread` Environment index records. Returns whether a
/// Project was removed.
pub fn remove(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    crate::project_trust::cancel_for_project(tx, project_id, profiles, now)?;
    open_items::delete_project(tx, project_id, now)?;
    let unlinked = threads::unlink_project(tx, project_id)?;
    terminals::delete_by_project(tx, project_id, now)?;
    let deleted = tx
        .prepare_cached("DELETE FROM projects WHERE id = ?1")?
        .execute([project_id.as_str()])?;
    if deleted > 0 {
        environment_index::delete(tx, PROJECT_RECORD_KIND, project_id.as_str(), now)?;
        environment_index::delete(tx, GIT_STATUS_RECORD_KIND, project_id.as_str(), now)?;
        paths_changed(tx)?;
    }
    for thread_id in &unlinked {
        crate::threads::index::publish(tx, thread_id, profiles, now)?;
    }
    Ok(deleted > 0)
}

/// Removes a Project and permanently deletes all of its Threads from the database and the
/// Environment index. Returns the number of deleted Threads, or `None` when there is no such
/// Project.
pub fn delete_with_threads(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    now: Timestamp,
) -> rusqlite::Result<Option<u64>> {
    if get(tx, project_id)?.is_none() {
        return Ok(None);
    }
    open_items::delete_project(tx, project_id, now)?;
    let thread_ids = threads::ids_by_project(tx, project_id)?;
    let mut deleted_threads = 0u64;
    for thread_id in &thread_ids {
        if threads::delete(tx, thread_id, now)? {
            deleted_threads += 1;
        }
    }
    terminals::delete_by_project(tx, project_id, now)?;
    tx.prepare_cached("DELETE FROM projects WHERE id = ?1")?
        .execute([project_id.as_str()])?;
    environment_index::delete(tx, PROJECT_RECORD_KIND, project_id.as_str(), now)?;
    environment_index::delete(tx, GIT_STATUS_RECORD_KIND, project_id.as_str(), now)?;
    paths_changed(tx)?;
    Ok(Some(deleted_threads))
}

/// Publishes `project` to the Environment index under [`PROJECT_RECORD_KIND`].
fn publish_record(tx: &mut WriteTx<'_>, project: &Project, now: Timestamp) -> rusqlite::Result<()> {
    let record = IndexRecord {
        kind: PROJECT_RECORD_KIND.to_owned(),
        key: project.id.as_str().to_owned(),
        value: serde_json::to_value(project).expect("a Project serializes to JSON"),
    };
    if environment_index::upsert(tx, &record, now)?.is_err() {
        tracing::error!(
            project_id = %project.id,
            "the Project record is too large for the Environment index"
        );
    }
    Ok(())
}

fn decode(row: &Row<'_>) -> rusqlite::Result<Project> {
    Ok(Project {
        id: ProjectId::new(row.get::<_, String>(0)?),
        path: row.get(1)?,
        title: row.get(2)?,
        found_by_root: row.get(3)?,
        missing: row.get(4)?,
        remote_url: row.get(5)?,
    })
}
