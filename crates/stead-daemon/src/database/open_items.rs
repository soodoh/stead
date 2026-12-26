//! Persistent per-Project Open items store and Environment index synchronisation.
//!
//! Each Project has one Open items record persisted across `open_items`, `open_item_threads`,
//! and `open_item_terminals`, and published to the Environment index under
//! [`OPEN_ITEMS_RECORD_KIND`] keyed by the Project's [`ProjectId`].
//!
//! Size limits ([`MAX_RECORD_LEN`]) are checked before modifying the database so the persisted
//! Open items tables and the published Environment index record never diverge, and refusals are
//! returned as typed [`OpenItemsError`] values rather than SQLite errors.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use rusqlite::{Connection, OptionalExtension, params};
use stead_protocol::Timestamp;
use stead_protocol::environment_index::{IndexRecord, MAX_RECORD_LEN};
use stead_protocol::layout::{
    ClientEditRefusal, LayoutOp, LayoutRefusal, LayoutViolation, SplitDirection, Tab, TabId,
    TabKind, TabPosition, ThreadLayout,
};
use stead_protocol::open_items::{MAX_LAYOUT_REVISION, OPEN_ITEMS_RECORD_KIND, OpenItemsRecord};
use stead_protocol::project::ProjectId;
use stead_protocol::request::{ErrorCode, RequestError};
use stead_protocol::terminal::TerminalId;
use stead_protocol::thread_log::ThreadId;

use super::thread_log::to_sql;
use super::{WriteTx, environment_index, json};
use crate::threads::fresh_id;

/// Why an Open items mutation was refused without touching the database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenItemsError {
    /// There is no such Project.
    UnknownProject(ProjectId),
    /// There is no such Thread, or it does not belong to the Project.
    UnknownThread(ThreadId),
    /// There is no such persisted Terminal, or it does not belong to the Project.
    UnknownTerminal(TerminalId),
    /// Placing a Terminal in a Thread layout requires a Thread id.
    PlacementRequiresThread,
    /// The Thread belongs to the Project but is not currently open in Open items.
    ThreadNotOpen(ThreadId),
    /// Compare-and-swap failed because the Thread's stored layout has moved past the expected
    /// revision. Carries the latest stored document for client conflict recovery.
    RevisionConflict {
        /// The latest stored layout document.
        latest: Box<ThreadLayout>,
    },
    /// The candidate layout broke a `stead-protocol` layout validation rule.
    InvalidLayout(LayoutViolation),
    /// A `stead-protocol` [`LayoutOp`] did not apply to the current layout.
    OpRefused(LayoutRefusal),
    /// A client layout edit tried to add, remove, or change a Tab that isn't a terminal Tab.
    ClientEditRefused(ClientEditRefusal),
    /// A revision exceeded [`MAX_LAYOUT_REVISION`].
    InvalidRevision(u64),
    /// Applying the change would push the Project's Open items Environment index record over
    /// [`MAX_RECORD_LEN`].
    RecordTooLarge,
}

impl fmt::Display for OpenItemsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownProject(project_id) => write!(f, "no Project {project_id}"),
            Self::UnknownThread(thread_id) => write!(f, "no Thread {thread_id} in this Project"),
            Self::UnknownTerminal(terminal_id) => {
                write!(f, "no Terminal {terminal_id} in this Project")
            }
            Self::PlacementRequiresThread => {
                f.write_str("placing a Terminal in a layout requires a Thread")
            }
            Self::ThreadNotOpen(thread_id) => write!(f, "Thread {thread_id} is not in Open items"),
            Self::RevisionConflict { latest } => write!(
                f,
                "layout revision conflict; latest revision is {}",
                latest.revision
            ),
            Self::InvalidLayout(violation) => violation.fmt(f),
            Self::OpRefused(refusal) => refusal.fmt(f),
            Self::ClientEditRefused(refusal) => refusal.fmt(f),
            Self::InvalidRevision(revision) => {
                write!(
                    f,
                    "layout revision {revision} exceeds the safe integer limit"
                )
            }
            Self::RecordTooLarge => {
                f.write_str("the Project's Open items record would exceed the maximum index size")
            }
        }
    }
}

impl std::error::Error for OpenItemsError {}

impl OpenItemsError {
    /// Maps an Open items refusal to its typed wire [`RequestError`].
    ///
    /// Callers handling `open_items_layout_edit` handle [`Self::RevisionConflict`] before calling
    /// this so conflicts return `ResponseBody::OpenItemsLayoutConflict` carrying `latest`.
    pub(crate) fn into_request_error(self) -> RequestError {
        let code = match &self {
            Self::UnknownProject(_) => ErrorCode::UnknownProject,
            Self::UnknownThread(_) => ErrorCode::UnknownThread,
            Self::ThreadNotOpen(_) => ErrorCode::ThreadNotOpen,
            Self::UnknownTerminal(_) | Self::OpRefused(LayoutRefusal::UnknownTerminal(_)) => {
                ErrorCode::UnknownTerminal
            }
            Self::PlacementRequiresThread | Self::OpRefused(_) => ErrorCode::InvalidPlacement,
            Self::InvalidLayout(_) | Self::InvalidRevision(_) => ErrorCode::InvalidLayout,
            Self::ClientEditRefused(_) => ErrorCode::NonTerminalTabEdit,
            Self::RecordTooLarge => ErrorCode::LayoutTooLarge,
            Self::RevisionConflict { .. } => {
                debug_assert!(
                    false,
                    "RevisionConflict should be returned as ResponseBody::OpenItemsLayoutConflict"
                );
                ErrorCode::InvalidLayout
            }
        };
        RequestError {
            code,
            message: self.to_string(),
        }
    }
}

/// Creates the persisted Open items record for a newly created Project and publishes it to the
/// Environment index.
pub fn init_project(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    tx.prepare_cached("INSERT OR IGNORE INTO open_items (project_id) VALUES (?1)")?
        .execute([project_id.as_str()])?;
    publish(tx, project_id, now)
}

/// Removes a Project's persisted Open items rows and deletes its Environment index record.
pub fn delete_project(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    tx.prepare_cached("DELETE FROM open_item_terminals WHERE project_id = ?1")?
        .execute([project_id.as_str()])?;
    tx.prepare_cached("DELETE FROM open_item_threads WHERE project_id = ?1")?
        .execute([project_id.as_str()])?;
    tx.prepare_cached("DELETE FROM open_items WHERE project_id = ?1")?
        .execute([project_id.as_str()])?;
    environment_index::delete(tx, OPEN_ITEMS_RECORD_KIND, project_id.as_str(), now)
}

/// Adds `thread_id` to `project_id`'s Open items with an empty layout at revision 0 (if not
/// already open) and publishes the updated Environment index record. Returns `Ok(true)` if the
/// Thread was newly added, or `Ok(false)` if it was already open.
pub fn open_thread(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<Result<bool, OpenItemsError>> {
    let Some(mut record) = get(tx, project_id)? else {
        return Ok(Err(OpenItemsError::UnknownProject(project_id.clone())));
    };
    if !thread_belongs_to_project(tx, project_id, thread_id)? {
        return Ok(Err(OpenItemsError::UnknownThread(thread_id.clone())));
    }
    if record.layouts.contains_key(thread_id) {
        return Ok(Ok(false));
    }

    let layout = ThreadLayout::new();
    record.threads.push(thread_id.clone());
    record.layouts.insert(thread_id.clone(), layout.clone());
    let index_record = match checked_index_record(&record)? {
        Ok(index_record) => index_record,
        Err(error) => return Ok(Err(error)),
    };

    let layout_json = json::encode(&layout)?;
    tx.prepare_cached(
        "INSERT INTO open_item_threads (project_id, thread_id, layout, revision)
         VALUES (?1, ?2, ?3, 0)",
    )?
    .execute(params![
        project_id.as_str(),
        thread_id.as_str(),
        layout_json
    ])?;
    upsert_checked(tx, &index_record, now)?;
    Ok(Ok(true))
}

/// Explicitly removes `thread_id` from `project_id`'s Open items without deleting the Thread
/// itself, and publishes the updated Environment index record. Returns whether the Thread was
/// open.
pub fn close_thread(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    let deleted = tx
        .prepare_cached("DELETE FROM open_item_threads WHERE project_id = ?1 AND thread_id = ?2")?
        .execute([project_id.as_str(), thread_id.as_str()])?;
    if deleted > 0 {
        publish(tx, project_id, now)?;
    }
    Ok(deleted > 0)
}

/// Removes `thread_id` (and any open Terminals owned by it) from Open items without publishing
/// yet, returning the Project whose Open items record changed so the caller can publish once
/// after finishing Thread deletion.
pub(super) fn remove_thread_rows(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<ProjectId>> {
    let thread_project: Option<String> = tx
        .prepare_cached("SELECT project_id FROM open_item_threads WHERE thread_id = ?1")?
        .query_row([thread_id.as_str()], |row| row.get(0))
        .optional()?;
    let terminal_project: Option<String> = tx
        .prepare_cached(
            "SELECT o.project_id
             FROM open_item_terminals AS o
             JOIN terminals AS t ON t.id = o.terminal_id
             WHERE t.thread_id = ?1
             LIMIT 1",
        )?
        .query_row([thread_id.as_str()], |row| row.get(0))
        .optional()?;
    let deleted_threads = tx
        .prepare_cached("DELETE FROM open_item_threads WHERE thread_id = ?1")?
        .execute([thread_id.as_str()])?;
    let deleted_terminals = tx
        .prepare_cached(
            "DELETE FROM open_item_terminals
             WHERE terminal_id IN (SELECT id FROM terminals WHERE thread_id = ?1)",
        )?
        .execute([thread_id.as_str()])?;
    if deleted_threads == 0 && deleted_terminals == 0 {
        return Ok(None);
    }
    Ok(thread_project.or(terminal_project).map(ProjectId::new))
}

/// Reads the persisted Open items record for `project_id`, or `None` if there is no such Project.
pub fn get(
    connection: &Connection,
    project_id: &ProjectId,
) -> rusqlite::Result<Option<OpenItemsRecord>> {
    let exists: Option<i64> = connection
        .prepare_cached("SELECT 1 FROM open_items WHERE project_id = ?1")?
        .query_row([project_id.as_str()], |row| row.get(0))
        .optional()?;
    if exists.is_none() {
        return Ok(None);
    }
    let mut threads = Vec::new();
    let mut layouts = BTreeMap::new();
    {
        let mut stmt = connection.prepare_cached(
            "SELECT thread_id, layout FROM open_item_threads
             WHERE project_id = ?1 ORDER BY position",
        )?;
        let rows = stmt.query_map([project_id.as_str()], |row| {
            let thread_id = ThreadId::new(row.get::<_, String>(0)?);
            let layout: ThreadLayout = json::get(row, 1)?;
            Ok((thread_id, layout))
        })?;
        for row in rows {
            let (thread_id, layout) = row?;
            threads.push(thread_id.clone());
            layouts.insert(thread_id, layout);
        }
    }
    let terminals: Vec<TerminalId> = connection
        .prepare_cached(
            "SELECT terminal_id FROM open_item_terminals
             WHERE project_id = ?1 ORDER BY position",
        )?
        .query_map([project_id.as_str()], |row| {
            Ok(TerminalId::new(row.get::<_, String>(0)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(OpenItemsRecord {
        project_id: project_id.clone(),
        threads,
        terminals,
        layouts,
    }))
}

/// Reads the persisted [`ThreadLayout`] for an open Thread in `project_id`, if open.
pub fn thread_layout(
    connection: &Connection,
    project_id: &ProjectId,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<ThreadLayout>> {
    connection
        .prepare_cached(
            "SELECT layout FROM open_item_threads WHERE project_id = ?1 AND thread_id = ?2",
        )?
        .query_row([project_id.as_str(), thread_id.as_str()], |row| {
            json::get(row, 0)
        })
        .optional()
}

/// Validates and stores a client-submitted [`ThreadLayout`] using revision compare-and-swap.
///
/// Checks revision safety bounds (`<= MAX_LAYOUT_REVISION`), compares `base_revision` against the
/// stored revision before terminal-membership or unknown-Tab checks (so stale edits referencing
/// concurrently closed Terminals yield [`OpenItemsError::RevisionConflict`] carrying the latest
/// document), validates `candidate` with [`ThreadLayout::validate`] against open non-ephemeral
/// Terminals belonging to `(project_id, thread_id)`, enforces [`ThreadLayout::check_client_edit`]
/// to protect non-terminal Tabs, checks [`MAX_RECORD_LEN`] before mutating SQLite, bumps the
/// revision by 1, and publishes the updated Project Open items record to the Environment index.
pub fn edit_layout(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    thread_id: &ThreadId,
    base_revision: u64,
    candidate: ThreadLayout,
    now: Timestamp,
) -> rusqlite::Result<Result<ThreadLayout, OpenItemsError>> {
    if base_revision > MAX_LAYOUT_REVISION {
        return Ok(Err(OpenItemsError::InvalidRevision(base_revision)));
    }
    if candidate.revision > MAX_LAYOUT_REVISION {
        return Ok(Err(OpenItemsError::InvalidRevision(candidate.revision)));
    }
    let (mut record, current) = match load_open_thread(tx, project_id, thread_id)? {
        Ok(loaded) => loaded,
        Err(error) => return Ok(Err(error)),
    };
    if base_revision != current.revision {
        return Ok(Err(OpenItemsError::RevisionConflict {
            latest: Box::new(current),
        }));
    }
    let next_revision = match next_safe_revision(current.revision) {
        Ok(rev) => rev,
        Err(error) => return Ok(Err(error)),
    };
    let allowed = allowed_thread_terminals(tx, project_id, thread_id)?;
    if let Err(violation) = candidate.validate(|id| allowed.contains(id)) {
        return Ok(Err(OpenItemsError::InvalidLayout(violation)));
    }
    if let Err(refusal) = current.check_client_edit(&candidate) {
        return Ok(Err(OpenItemsError::ClientEditRefused(refusal)));
    }
    // Copy the stored non-terminal Tabs verbatim into the accepted document so e.g. a stored float
    // `1.0` that a JavaScript client serialized back as `1` keeps its exact stored JSON.
    let stored_non_terminal: HashMap<&TabId, &Tab> = current
        .tabs
        .iter()
        .filter(|tab| !matches!(tab.kind, TabKind::Terminal { .. }))
        .map(|tab| (&tab.id, tab))
        .collect();
    let mut next = candidate;
    for tab in &mut next.tabs {
        if let Some(stored_tab) = stored_non_terminal.get(&tab.id) {
            *tab = (*stored_tab).clone();
        }
    }
    next.revision = next_revision;
    commit_thread_layout(tx, &mut record, thread_id, current.revision, next, now)
}

/// Applies a pure [`LayoutOp`] to an open Thread's layout (with optional compare-and-swap on
/// `expected_revision`), validates the resulting layout against open non-ephemeral Terminals
/// belonging to `(project_id, thread_id)`, checks [`MAX_RECORD_LEN`] before mutating SQLite,
/// bumps the revision by 1, and publishes the updated Open items record to the Environment index.
pub fn apply_op(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    thread_id: &ThreadId,
    expected_revision: Option<u64>,
    op: &LayoutOp,
    now: Timestamp,
) -> rusqlite::Result<Result<ThreadLayout, OpenItemsError>> {
    if let Some(base) = expected_revision
        && base > MAX_LAYOUT_REVISION
    {
        return Ok(Err(OpenItemsError::InvalidRevision(base)));
    }
    let (mut record, current) = match load_open_thread(tx, project_id, thread_id)? {
        Ok(loaded) => loaded,
        Err(error) => return Ok(Err(error)),
    };
    if let Some(base) = expected_revision
        && base != current.revision
    {
        return Ok(Err(OpenItemsError::RevisionConflict {
            latest: Box::new(current),
        }));
    }
    let next_revision = match next_safe_revision(current.revision) {
        Ok(rev) => rev,
        Err(error) => return Ok(Err(error)),
    };
    let mut next = match op.apply(&current) {
        Ok(next) => next,
        Err(refusal) => return Ok(Err(OpenItemsError::OpRefused(refusal))),
    };
    let allowed = allowed_thread_terminals(tx, project_id, thread_id)?;
    if let Err(violation) = next.validate(|id| allowed.contains(id)) {
        return Ok(Err(OpenItemsError::InvalidLayout(violation)));
    }
    next.revision = next_revision;
    commit_thread_layout(tx, &mut record, thread_id, current.revision, next, now)
}

/// Where Steady places a newly opened non-ephemeral Terminal in its Thread's layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalPlacement {
    /// In the conversation Tab's terminal Pane (and shows it).
    ConversationPane,
    /// In a new terminal Tab at `position`, with an optional Tab id (generated when `None`) and
    /// optional initial Tab name.
    NewTab {
        /// Where the new Tab goes among the Thread's Tabs.
        position: TabPosition,
        /// Explicit Tab id, or `None` to assign a fresh ULID.
        tab_id: Option<TabId>,
        /// Optional initial Tab name (for example `"setup"` for a Worktree setup Tab).
        name: Option<String>,
    },
    /// Split from an existing Pane in a terminal Tab.
    Split {
        /// The Terminal whose Pane is split.
        target: TerminalId,
        /// Whether the new Pane goes beside or below `target`.
        direction: SplitDirection,
    },
}

impl TerminalPlacement {
    /// Placement for a Worktree setup Terminal: a new terminal Tab at the end of the Thread's
    /// Tabs, optionally named.
    pub fn worktree_setup(name: Option<String>) -> Self {
        Self::NewTab {
            position: TabPosition::End,
            tab_id: None,
            name,
        }
    }
}

/// Read-only pre-flight check for opening `terminal_id` (not yet inserted into `terminals`) in
/// `project_id`'s Open items with an optional `placement`, verifying Project/Thread ownership,
/// layout operation validity, safe revision bounds, and [`MAX_RECORD_LEN`] before starting a PTY
/// holder process.
pub fn check_terminal_open(
    connection: &Connection,
    project_id: &ProjectId,
    thread_id: Option<&ThreadId>,
    terminal_id: &TerminalId,
    placement: Option<TerminalPlacement>,
    now: Timestamp,
) -> rusqlite::Result<Result<(), OpenItemsError>> {
    let planned = plan_terminal_open(
        connection,
        project_id,
        thread_id,
        terminal_id,
        placement,
        now,
    )?;
    Ok(planned.map(|_| ()))
}

/// Atomically validates opening a non-ephemeral Terminal in `project_id`'s Open items (with an
/// optional `placement` in `thread_id`'s layout) and [`MAX_RECORD_LEN`], runs `insert_terminal`
/// to insert the row into `terminals` and publish its `terminal` index record, inserts the row
/// into `open_item_terminals`, updates `open_item_threads` via CAS when placed, and publishes the
/// updated Project Open items record — all inside `tx`.
///
/// If validation or [`MAX_RECORD_LEN`] fails, `insert_terminal` is never called and nothing in
/// SQLite or the Environment index is modified.
pub fn open_terminal_atomically<F>(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    thread_id: Option<&ThreadId>,
    terminal_id: &TerminalId,
    placement: Option<TerminalPlacement>,
    now: Timestamp,
    insert_terminal: F,
) -> rusqlite::Result<Result<Option<ThreadLayout>, OpenItemsError>>
where
    F: FnOnce(&mut WriteTx<'_>) -> rusqlite::Result<()>,
{
    let planned = match plan_terminal_open(tx, project_id, thread_id, terminal_id, placement, now)?
    {
        Ok(planned) => planned,
        Err(error) => return Ok(Err(error)),
    };
    insert_terminal(tx)?;
    tx.prepare_cached("INSERT INTO open_item_terminals (project_id, terminal_id) VALUES (?1, ?2)")?
        .execute([project_id.as_str(), terminal_id.as_str()])?;
    let layout = if let Some(update) = planned.layout_update {
        update_thread_layout_row(
            tx,
            project_id,
            &update.thread_id,
            update.expected_revision,
            &update.next,
        )?;
        Some(update.next)
    } else {
        None
    };
    upsert_checked(tx, &planned.index_record, now)?;
    Ok(Ok(layout))
}

struct PlannedLayoutUpdate {
    thread_id: ThreadId,
    expected_revision: u64,
    next: ThreadLayout,
}

struct PlannedTerminalOpen {
    layout_update: Option<PlannedLayoutUpdate>,
    index_record: IndexRecord,
}

fn plan_terminal_open(
    connection: &Connection,
    project_id: &ProjectId,
    thread_id: Option<&ThreadId>,
    terminal_id: &TerminalId,
    placement: Option<TerminalPlacement>,
    now: Timestamp,
) -> rusqlite::Result<Result<PlannedTerminalOpen, OpenItemsError>> {
    let Some(mut record) = get(connection, project_id)? else {
        return Ok(Err(OpenItemsError::UnknownProject(project_id.clone())));
    };
    if record.terminals.contains(terminal_id) {
        return Ok(Err(OpenItemsError::OpRefused(
            LayoutRefusal::TerminalInUse(terminal_id.clone()),
        )));
    }
    if let Some(thread_id) = thread_id
        && !thread_belongs_to_project(connection, project_id, thread_id)?
    {
        return Ok(Err(OpenItemsError::UnknownThread(thread_id.clone())));
    }
    record.terminals.push(terminal_id.clone());
    let layout_update = match placement {
        Some(placement) => {
            let Some(thread_id) = thread_id else {
                return Ok(Err(OpenItemsError::PlacementRequiresThread));
            };
            let planned = match plan_placement(
                connection,
                &record,
                PlacementTarget {
                    project_id,
                    thread_id,
                    terminal_id,
                    placement,
                },
                TerminalMembership::Opening,
                now,
            )? {
                Ok(planned) => planned,
                Err(error) => return Ok(Err(error)),
            };
            record
                .layouts
                .insert(thread_id.clone(), planned.next.clone());
            Some(PlannedLayoutUpdate {
                thread_id: thread_id.clone(),
                expected_revision: planned.expected_revision,
                next: planned.next,
            })
        }
        None => None,
    };
    let index_record = match checked_index_record(&record)? {
        Ok(index_record) => index_record,
        Err(error) => return Ok(Err(error)),
    };
    Ok(Ok(PlannedTerminalOpen {
        layout_update,
        index_record,
    }))
}

/// Steady layout-mutation hook: places an already-open non-ephemeral Terminal belonging to
/// `(project_id, thread_id)` into `thread_id`'s layout using `placement` (applied via pure
/// `stead-protocol` [`LayoutOp`]s), validates the result, checks [`MAX_RECORD_LEN`], bumps the
/// revision, and publishes the updated Open items record.
pub fn place_terminal(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    thread_id: &ThreadId,
    terminal_id: &TerminalId,
    placement: TerminalPlacement,
    now: Timestamp,
) -> rusqlite::Result<Result<ThreadLayout, OpenItemsError>> {
    place_terminal_returning_tab(tx, project_id, thread_id, terminal_id, placement, now)
        .map(|result| result.map(|(layout, _)| layout))
}

/// Steady layout-mutation hook: opens an already-open Worktree setup Terminal as a new Tab at
/// the end of `thread_id`'s layout, returning the assigned [`TabId`] and updated
/// [`ThreadLayout`].
pub fn open_worktree_setup_tab(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    thread_id: &ThreadId,
    terminal_id: &TerminalId,
    name: Option<String>,
    now: Timestamp,
) -> rusqlite::Result<Result<(TabId, ThreadLayout), OpenItemsError>> {
    let placement = TerminalPlacement::worktree_setup(name);
    place_terminal_returning_tab(tx, project_id, thread_id, terminal_id, placement, now).map(
        |result| {
            result.map(|(layout, tab_id)| {
                (
                    tab_id.expect("worktree_setup placement always assigns a TabId"),
                    layout,
                )
            })
        },
    )
}

fn place_terminal_returning_tab(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    thread_id: &ThreadId,
    terminal_id: &TerminalId,
    placement: TerminalPlacement,
    now: Timestamp,
) -> rusqlite::Result<Result<(ThreadLayout, Option<TabId>), OpenItemsError>> {
    let Some(mut record) = get(tx, project_id)? else {
        return Ok(Err(OpenItemsError::UnknownProject(project_id.clone())));
    };
    if !thread_belongs_to_project(tx, project_id, thread_id)? {
        return Ok(Err(OpenItemsError::UnknownThread(thread_id.clone())));
    }
    let planned = match plan_placement(
        tx,
        &record,
        PlacementTarget {
            project_id,
            thread_id,
            terminal_id,
            placement,
        },
        TerminalMembership::Existing,
        now,
    )? {
        Ok(planned) => planned,
        Err(error) => return Ok(Err(error)),
    };
    let committed = commit_thread_layout(
        tx,
        &mut record,
        thread_id,
        planned.expected_revision,
        planned.next,
        now,
    )?;
    Ok(committed.map(|layout| (layout, planned.tab_id)))
}

struct PlacementTarget<'a> {
    project_id: &'a ProjectId,
    thread_id: &'a ThreadId,
    terminal_id: &'a TerminalId,
    placement: TerminalPlacement,
}

enum TerminalMembership {
    /// The Terminal row already exists in `open_item_terminals` and `terminals`.
    Existing,
    /// The Terminal is being opened in this transaction and is not yet inserted.
    Opening,
}

struct PlannedPlacement {
    expected_revision: u64,
    next: ThreadLayout,
    tab_id: Option<TabId>,
}

fn plan_placement(
    connection: &Connection,
    record: &OpenItemsRecord,
    target: PlacementTarget<'_>,
    membership: TerminalMembership,
    now: Timestamp,
) -> rusqlite::Result<Result<PlannedPlacement, OpenItemsError>> {
    let PlacementTarget {
        project_id,
        thread_id,
        terminal_id,
        placement,
    } = target;
    let Some(current) = record.layouts.get(thread_id) else {
        return Ok(Err(OpenItemsError::ThreadNotOpen(thread_id.clone())));
    };
    let next_revision = match next_safe_revision(current.revision) {
        Ok(rev) => rev,
        Err(error) => return Ok(Err(error)),
    };
    let (mut next, tab_id) = match apply_placement(current, terminal_id, placement, now)? {
        Ok(applied) => applied,
        Err(error) => return Ok(Err(error)),
    };
    let mut allowed = allowed_thread_terminals(connection, project_id, thread_id)?;
    if matches!(membership, TerminalMembership::Opening) {
        allowed.insert(terminal_id.clone());
    }
    if let Err(violation) = next.validate(|id| allowed.contains(id)) {
        return Ok(Err(OpenItemsError::InvalidLayout(violation)));
    }
    next.revision = next_revision;
    Ok(Ok(PlannedPlacement {
        expected_revision: current.revision,
        next,
        tab_id,
    }))
}

fn apply_placement(
    current: &ThreadLayout,
    terminal_id: &TerminalId,
    placement: TerminalPlacement,
    now: Timestamp,
) -> rusqlite::Result<Result<(ThreadLayout, Option<TabId>), OpenItemsError>> {
    match placement {
        TerminalPlacement::ConversationPane => {
            let op = LayoutOp::SetConversationPane {
                terminal: terminal_id.clone(),
            };
            Ok(op
                .apply(current)
                .map(|next| (next, None))
                .map_err(OpenItemsError::OpRefused))
        }
        TerminalPlacement::NewTab {
            position,
            tab_id,
            name,
        } => {
            let tab = match tab_id {
                Some(id) => id,
                None => TabId::new(fresh_id(now)?.to_string()),
            };
            let open = LayoutOp::OpenTab {
                tab: tab.clone(),
                terminal: terminal_id.clone(),
                position,
            };
            let mut next = match open.apply(current) {
                Ok(next) => next,
                Err(refusal) => return Ok(Err(OpenItemsError::OpRefused(refusal))),
            };
            if name.is_some() {
                let rename = LayoutOp::RenameTab {
                    tab: tab.clone(),
                    name,
                };
                next = match rename.apply(&next) {
                    Ok(next) => next,
                    Err(refusal) => return Ok(Err(OpenItemsError::OpRefused(refusal))),
                };
            }
            Ok(Ok((next, Some(tab))))
        }
        TerminalPlacement::Split { target, direction } => {
            let op = LayoutOp::SplitPane {
                pane: target,
                direction,
                terminal: terminal_id.clone(),
            };
            Ok(op
                .apply(current)
                .map(|next| (next, None))
                .map_err(OpenItemsError::OpRefused))
        }
    }
}

/// Adds an already-inserted non-ephemeral Terminal to its Project's Open items and publishes the
/// updated Environment index record. Refuses with [`OpenItemsError::RecordTooLarge`] without
/// mutating `open_item_terminals` if the resulting index record would exceed [`MAX_RECORD_LEN`].
pub fn add_terminal(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    terminal_id: &TerminalId,
    now: Timestamp,
) -> rusqlite::Result<Result<bool, OpenItemsError>> {
    let Some(mut record) = get(tx, project_id)? else {
        return Ok(Err(OpenItemsError::UnknownProject(project_id.clone())));
    };
    if !terminal_belongs_to_project(tx, project_id, terminal_id)? {
        return Ok(Err(OpenItemsError::UnknownTerminal(terminal_id.clone())));
    }
    if record.terminals.contains(terminal_id) {
        return Ok(Ok(false));
    }
    record.terminals.push(terminal_id.clone());
    let index_record = match checked_index_record(&record)? {
        Ok(index_record) => index_record,
        Err(error) => return Ok(Err(error)),
    };
    tx.prepare_cached("INSERT INTO open_item_terminals (project_id, terminal_id) VALUES (?1, ?2)")?
        .execute([project_id.as_str(), terminal_id.as_str()])?;
    upsert_checked(tx, &index_record, now)?;
    Ok(Ok(true))
}

/// Removes a non-ephemeral Terminal from its Project's Open items and, if present in its
/// Thread's layout, removes it via [`LayoutOp::RemoveTerminal`] (collapsing single-child splits
/// and closing empty terminal Tabs while preserving non-terminal Tabs), then publishes the
/// updated Environment index record.
///
/// Called automatically when a Terminal is explicitly closed or when an `on_exit = "close"`
/// Terminal exits.
pub fn remove_terminal(
    tx: &mut WriteTx<'_>,
    terminal_id: &TerminalId,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    let owner: Option<(ProjectId, Option<ThreadId>)> = tx
        .prepare_cached("SELECT project_id, thread_id FROM terminals WHERE id = ?1")?
        .query_row([terminal_id.as_str()], |row| {
            Ok((
                ProjectId::new(row.get::<_, String>(0)?),
                row.get::<_, Option<String>>(1)?.map(ThreadId::new),
            ))
        })
        .optional()?;
    let deleted_row = tx
        .prepare_cached("DELETE FROM open_item_terminals WHERE terminal_id = ?1")?
        .execute([terminal_id.as_str()])?;
    let Some((project_id, thread_id)) = owner else {
        return Ok(deleted_row > 0);
    };
    let mut layout_changed = false;
    if let Some(thread_id) = &thread_id
        && let Some(current) = thread_layout(tx, &project_id, thread_id)?
        && current.terminals().contains(&terminal_id)
    {
        let op = LayoutOp::RemoveTerminal {
            terminal: terminal_id.clone(),
        };
        let mut next = op
            .apply(&current)
            .expect("terminal verified present in valid stored layout");
        #[cfg(debug_assertions)]
        {
            let allowed = allowed_thread_terminals(tx, &project_id, thread_id)?;
            debug_assert!(
                next.validate(|id| allowed.contains(id)).is_ok(),
                "removing a Terminal from a valid layout must yield a valid layout"
            );
        }
        // Terminal removal cannot be refused; clamp at MAX_LAYOUT_REVISION only if a Thread ever
        // reaches 2^53 - 1 edits so the revision remains exact in TypeScript.
        next.revision = if current.revision >= MAX_LAYOUT_REVISION {
            tracing::error!(
                %project_id,
                %thread_id,
                revision = current.revision,
                "Thread layout revision reached MAX_LAYOUT_REVISION during Terminal removal"
            );
            MAX_LAYOUT_REVISION
        } else {
            current.revision + 1
        };
        update_thread_layout_row(tx, &project_id, thread_id, current.revision, &next)?;
        layout_changed = true;
    }
    if deleted_row > 0 || layout_changed {
        publish(tx, &project_id, now)?;
    }
    Ok(deleted_row > 0 || layout_changed)
}

/// Publishes `project_id`'s current persisted Open items record to the Environment index.
pub(super) fn publish(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let Some(record) = get(tx, project_id)? else {
        return Ok(());
    };
    let index_record = to_index_record(&record);
    if environment_index::upsert(tx, &index_record, now)?.is_err() {
        tracing::error!(
            %project_id,
            max_len = MAX_RECORD_LEN,
            "the Open items record is too large for the Environment index"
        );
    }
    Ok(())
}

/// Publishes every Project's persisted Open items record (used on startup to backfill databases
/// migrated from before `open_items` index records existed).
pub fn publish_all(tx: &mut WriteTx<'_>, now: Timestamp) -> rusqlite::Result<()> {
    let project_ids: Vec<ProjectId> = tx
        .prepare_cached("SELECT project_id FROM open_items ORDER BY project_id")?
        .query_map([], |row| Ok(ProjectId::new(row.get::<_, String>(0)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for project_id in project_ids {
        publish(tx, &project_id, now)?;
    }
    Ok(())
}

fn load_open_thread(
    connection: &Connection,
    project_id: &ProjectId,
    thread_id: &ThreadId,
) -> rusqlite::Result<Result<(OpenItemsRecord, ThreadLayout), OpenItemsError>> {
    let Some(record) = get(connection, project_id)? else {
        return Ok(Err(OpenItemsError::UnknownProject(project_id.clone())));
    };
    if !thread_belongs_to_project(connection, project_id, thread_id)? {
        return Ok(Err(OpenItemsError::UnknownThread(thread_id.clone())));
    }
    let Some(current) = record.layouts.get(thread_id).cloned() else {
        return Ok(Err(OpenItemsError::ThreadNotOpen(thread_id.clone())));
    };
    Ok(Ok((record, current)))
}

fn next_safe_revision(current: u64) -> Result<u64, OpenItemsError> {
    let next = current.saturating_add(1);
    if current >= MAX_LAYOUT_REVISION {
        return Err(OpenItemsError::InvalidRevision(next));
    }
    Ok(next)
}

fn allowed_thread_terminals(
    connection: &Connection,
    project_id: &ProjectId,
    thread_id: &ThreadId,
) -> rusqlite::Result<HashSet<TerminalId>> {
    connection
        .prepare_cached(
            "SELECT o.terminal_id
             FROM open_item_terminals AS o
             JOIN terminals AS t ON t.id = o.terminal_id
             WHERE o.project_id = ?1 AND t.thread_id = ?2",
        )?
        .query_map([project_id.as_str(), thread_id.as_str()], |row| {
            Ok(TerminalId::new(row.get::<_, String>(0)?))
        })?
        .collect()
}

fn commit_thread_layout(
    tx: &mut WriteTx<'_>,
    record: &mut OpenItemsRecord,
    thread_id: &ThreadId,
    expected_revision: u64,
    next: ThreadLayout,
    now: Timestamp,
) -> rusqlite::Result<Result<ThreadLayout, OpenItemsError>> {
    record.layouts.insert(thread_id.clone(), next.clone());
    let index_record = match checked_index_record(record)? {
        Ok(index_record) => index_record,
        Err(error) => return Ok(Err(error)),
    };
    update_thread_layout_row(tx, &record.project_id, thread_id, expected_revision, &next)?;
    upsert_checked(tx, &index_record, now)?;
    Ok(Ok(next))
}

fn update_thread_layout_row(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    thread_id: &ThreadId,
    expected_revision: u64,
    next: &ThreadLayout,
) -> rusqlite::Result<()> {
    let layout_json = json::encode(next)?;
    let updated = tx
        .prepare_cached(
            "UPDATE open_item_threads
             SET layout = ?3, revision = ?4
             WHERE project_id = ?1 AND thread_id = ?2 AND revision = ?5",
        )?
        .execute(params![
            project_id.as_str(),
            thread_id.as_str(),
            layout_json,
            to_sql(next.revision),
            to_sql(expected_revision),
        ])?;
    if updated != 1 {
        return Err(rusqlite::Error::StatementChangedRows(updated));
    }
    Ok(())
}

fn terminal_belongs_to_project(
    connection: &Connection,
    project_id: &ProjectId,
    terminal_id: &TerminalId,
) -> rusqlite::Result<bool> {
    let found: Option<i64> = connection
        .prepare_cached("SELECT 1 FROM terminals WHERE id = ?1 AND project_id = ?2")?
        .query_row([terminal_id.as_str(), project_id.as_str()], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(found.is_some())
}

fn thread_belongs_to_project(
    connection: &Connection,
    project_id: &ProjectId,
    thread_id: &ThreadId,
) -> rusqlite::Result<bool> {
    let found: Option<i64> = connection
        .prepare_cached("SELECT 1 FROM threads WHERE id = ?1 AND project_id = ?2")?
        .query_row([thread_id.as_str(), project_id.as_str()], |row| row.get(0))
        .optional()?;
    Ok(found.is_some())
}

fn to_index_record(record: &OpenItemsRecord) -> IndexRecord {
    IndexRecord {
        kind: OPEN_ITEMS_RECORD_KIND.to_owned(),
        key: record.project_id.as_str().to_owned(),
        value: serde_json::to_value(record).expect("an OpenItemsRecord serializes to JSON"),
    }
}

fn checked_index_record(
    record: &OpenItemsRecord,
) -> rusqlite::Result<Result<IndexRecord, OpenItemsError>> {
    let index_record = to_index_record(record);
    if json::encode(&index_record)?.len() > MAX_RECORD_LEN {
        return Ok(Err(OpenItemsError::RecordTooLarge));
    }
    Ok(Ok(index_record))
}

fn upsert_checked(
    tx: &mut WriteTx<'_>,
    index_record: &IndexRecord,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let upserted = environment_index::upsert(tx, index_record, now)?;
    debug_assert!(
        upserted.is_ok(),
        "pre-checked Open items index record must fit within MAX_RECORD_LEN"
    );
    Ok(())
}
