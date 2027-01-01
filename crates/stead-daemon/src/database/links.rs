//! What each Thread is linked to on the forge, and what the forge last said about it, with the
//! `thread_links` record of the Environment index.
//!
//! A link is there for up to three reasons, and goes once none is left:
//!
//! - somebody [linked](link) it: the owner, an agent or a workflow;
//! - it is a pull request from the branch that the Thread is on now;
//! - the Thread owns it.
//!
//! A Thread owns a pull request that the owner linked, and one from the branch of its own Worktree,
//! or of the git worktree that T3 Code made for a migrated Thread. It goes on owning that one when
//! the Worktree moves on to another branch. A pull request from the branch of a checkout that isn't the
//! Thread's own is only context, like one that an agent, a workflow or T3 Code linked.

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, params};
use stead_protocol::Timestamp;
use stead_protocol::environment_index::IndexRecord;
use stead_protocol::forge::{
    IssueCard, PullRequestCard, THREAD_LINKS_RECORD_KIND, ThreadLinksRecord,
};
use stead_protocol::git_status::{GIT_STATUS_RECORD_KIND, PullRequestBadge, PullRequestState};
use stead_protocol::thread::ThreadState;
use stead_protocol::thread_log::ThreadId;

use super::thread_log::{from_sql, to_sql};
use super::threads::get_optional_timestamp;
use super::{WriteTx, environment_index, json, migration, threads, worktrees};
use crate::forge::{Item, LinkKind, PullRequest, Reference, Repository};
use crate::git_status;

/// Who linked something to a Thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkedBy {
    /// The owner, by hand. The Thread owns a pull request that is linked so.
    Owner,
    /// An agent or a workflow, for context.
    Agent,
    /// T3 Code had it, for context, whoever linked it there.
    Migration,
}

/// One of a Thread's links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredLink {
    id: i64,
    /// What it leads to.
    pub reference: Reference,
    /// Whether somebody linked it explicitly (owner, agent, or workflow), rather than only
    /// branch detection.
    pub is_linked: bool,
    /// Whether it is a pull request from the branch that the Thread is on.
    pub is_on_branch: bool,
    /// Since when the Thread owns the pull request, if it does.
    pub owned_since: Option<Timestamp>,
    /// What the forge last said about it, once it has.
    pub item: Option<Item>,
}

impl StoredLink {
    /// What the forge last said about the pull request, if it is one.
    pub fn pull_request(&self) -> Option<&PullRequest> {
        match &self.item {
            Some(Item::PullRequest(pull_request)) => Some(pull_request),
            _ => None,
        }
    }
}

/// Links `reference` to a Thread, or notes that `by` has linked it too.
pub fn link(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    reference: &Reference,
    by: LinkedBy,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let is_owned = by == LinkedBy::Owner && reference.kind == LinkKind::PullRequest;
    tx.prepare_cached(
        "INSERT INTO thread_links (thread_id, repository, kind, number, is_linked, owned_since)
         VALUES (?1, ?2, ?3, ?4, 1, ?5)
         ON CONFLICT DO UPDATE SET
             is_linked = 1, owned_since = ifnull(owned_since, excluded.owned_since)",
    )?
    .execute(params![
        thread_id.as_str(),
        reference.repository.to_string(),
        json::encode(&reference.kind)?,
        to_sql(reference.number),
        is_owned.then(|| now.unix_millis()),
    ])?;
    publish(tx, thread_id, now)
}

/// Outcome of calling [`unlink`] on a Thread's link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnlinkOutcome {
    /// The link was removed and the Environment index updated.
    Unlinked,
    /// No matching link existed on the Thread.
    NotLinked,
    /// Refused because the pull request comes from the Thread's current branch.
    OnBranch,
    /// Refused because the Thread owns the pull request.
    Owned,
}

/// Removes a context-only link from a Thread.
///
/// Refuses pull requests from the Thread's current branch (`is_on_branch`) and pull requests
/// owned by the Thread (`owned_since IS NOT NULL`) without mutating them.
pub fn unlink(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    reference: &Reference,
    now: Timestamp,
) -> rusqlite::Result<UnlinkOutcome> {
    let found: Option<(i64, bool, bool)> = tx
        .prepare_cached(
            "SELECT id, is_on_branch, owned_since IS NOT NULL
             FROM thread_links
             WHERE thread_id = ?1 AND repository = ?2 AND kind = ?3 AND number = ?4",
        )?
        .query_row(
            params![
                thread_id.as_str(),
                reference.repository.to_string(),
                json::encode(&reference.kind)?,
                to_sql(reference.number),
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((id, is_on_branch, is_owned)) = found else {
        return Ok(UnlinkOutcome::NotLinked);
    };
    if is_on_branch {
        return Ok(UnlinkOutcome::OnBranch);
    }
    if is_owned {
        return Ok(UnlinkOutcome::Owned);
    }
    tx.prepare_cached("DELETE FROM thread_links WHERE id = ?1")?
        .execute([id])?;
    publish(tx, thread_id, now)?;
    Ok(UnlinkOutcome::Unlinked)
}

/// A Thread's links, in the order they were made in.
pub fn of_thread(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Vec<StoredLink>> {
    connection
        .prepare_cached(
            "SELECT id, repository, kind, number, is_linked, is_on_branch, owned_since, item
             FROM thread_links WHERE thread_id = ?1 ORDER BY id",
        )?
        .query_map([thread_id.as_str()], decode)?
        .collect()
}

/// What the forge last recorded in `thread_links` for pull request `number` in `repository`, if
/// any Thread has a cached record of it.
pub fn stored_pull_request(
    connection: &Connection,
    repository: &Repository,
    number: u64,
) -> rusqlite::Result<Option<PullRequest>> {
    let mut statement = connection.prepare_cached(
        "SELECT item FROM thread_links
         WHERE repository = ?1 AND kind = ?2 AND number = ?3 AND item IS NOT NULL
         ORDER BY id DESC",
    )?;
    let rows = statement.query_map(
        params![
            repository.to_string(),
            json::encode(&LinkKind::PullRequest)?,
            to_sql(number),
        ],
        |row| json::get::<Item>(row, 0),
    )?;
    for row in rows {
        if let Item::PullRequest(pr) = row? {
            return Ok(Some(pr));
        }
    }
    Ok(None)
}

/// What the forge says about a Thread's links and branch.
#[derive(Clone, Debug, Default)]
pub struct News {
    /// The branch that it was asked about, if it answered.
    pub branch: Option<BranchNews>,
    /// What it says about each link that it could be asked about.
    pub items: Vec<(Reference, Item)>,
}

/// Which pull requests there are from a Thread's branch.
#[derive(Clone, Debug)]
pub struct BranchNews {
    /// The branch, or `None` for a Thread that is on none.
    pub name: Option<String>,
    /// The pull requests from it that are open, or closed not long ago.
    pub pull_requests: Vec<Reference>,
}

/// Records what the forge says about a Thread. If that is that a pull request which the Thread owns
/// has merged or closed, and `archives_on_close`, the Thread is to be archived once
/// [none is open](pull_requests_closed_at).
pub fn record(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    news: News,
    archives_on_close: bool,
    now: Timestamp,
) -> rusqlite::Result<()> {
    // It can have been deleted since.
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(());
    }
    let had_links = !of_thread(tx, thread_id)?.is_empty();
    // It can be on another branch since. Then that one is asked about next.
    if let Some(branch) = news.branch
        && branch.name == branch_of(tx, thread_id)?
    {
        set_on_branch(tx, thread_id, &branch.pull_requests, now)?;
    }
    let links = of_thread(tx, thread_id)?;
    if !had_links && links.is_empty() {
        return Ok(());
    }
    let closed_before = pull_requests_closed_at(tx, thread_id)?;
    for (reference, item) in news.items {
        if let Some(link) = links.iter().find(|link| link.reference == reference) {
            set_item(tx, thread_id, link, item, archives_on_close)?;
        }
    }
    if closed_before.is_none() && pull_requests_closed_at(tx, thread_id)?.is_some() {
        tx.recheck_archive();
    }
    publish(tx, thread_id, now)
}

/// The branch that a Thread is on, as its `git_status` record has it.
fn branch_of(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<Option<String>> {
    let status = environment_index::get(connection, GIT_STATUS_RECORD_KIND, thread_id.as_str())?;
    Ok(status.and_then(|status| Some(status.get("branch")?.as_str()?.to_owned())))
}

/// Makes `pull_requests` the ones from the branch that the Thread is on.
fn set_on_branch(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    pull_requests: &[Reference],
    now: Timestamp,
) -> rusqlite::Result<()> {
    // One that had closed before the Thread came to the branch is no news to it.
    let has_own_worktree = worktrees::of_thread(tx, thread_id)?.is_some()
        || migration::has_t3_worktree(tx, thread_id)?;
    let owned_since = if has_own_worktree {
        let since = threads::branch_since(tx, thread_id)?.unwrap_or(now);
        Some(since.unix_millis())
    } else {
        None
    };
    tx.prepare_cached("UPDATE thread_links SET is_on_branch = 0 WHERE thread_id = ?1")?
        .execute([thread_id.as_str()])?;
    for reference in pull_requests {
        tx.prepare_cached(
            "INSERT INTO thread_links
             (thread_id, repository, kind, number, is_on_branch, owned_since)
             VALUES (?1, ?2, ?3, ?4, 1, ?5)
             ON CONFLICT DO UPDATE SET
                 is_on_branch = 1, owned_since = ifnull(owned_since, excluded.owned_since)",
        )?
        .execute(params![
            thread_id.as_str(),
            reference.repository.to_string(),
            json::encode(&reference.kind)?,
            to_sql(reference.number),
            owned_since,
        ])?;
    }
    tx.prepare_cached(
        "DELETE FROM thread_links
         WHERE thread_id = ?1 AND NOT is_linked AND NOT is_on_branch AND owned_since IS NULL",
    )?
    .execute([thread_id.as_str()])?;
    Ok(())
}

/// Records what the forge says about what `link` leads to.
fn set_item(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    link: &StoredLink,
    mut item: Item,
    archives_on_close: bool,
) -> rusqlite::Result<()> {
    // What it was when the login could still see it is better than nothing.
    if item == Item::Missing && link.item.is_some() {
        return Ok(());
    }
    if let Item::PullRequest(pull_request) = &mut item {
        let before = link.pull_request();
        if pull_request.is_open() {
            // What it last was is better than nothing.
            if pull_request.readiness.is_none() {
                pull_request.readiness = before.and_then(|before| before.readiness.clone());
            }
        // It can have opened and closed between two looks, but it counts only if it closed while
        // the Thread owned it.
        } else if before.is_none_or(PullRequest::is_open)
            && let (Some(owned_since), Some(closed_at)) = (link.owned_since, pull_request.closed_at)
            && closed_at >= owned_since
        {
            if archives_on_close {
                threads::pull_request_closed(tx, thread_id, closed_at)?;
            } else {
                threads::forget_closed_pull_requests(tx, thread_id)?;
            }
        }
    }
    tx.prepare_cached("UPDATE thread_links SET item = ?2 WHERE id = ?1")?
        .execute(params![link.id, json::encode(&item)?])?;
    Ok(())
}

/// The hook for auto-archive: when the last open pull request that a Thread owns merged or closed,
/// while the Thread is still to be archived for that. It is `None` as long as the Thread owns one
/// that is open, or that may be because the forge hasn't said yet.
pub fn pull_requests_closed_at(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<Timestamp>> {
    let may_be_open = |link: &StoredLink| {
        link.owned_since.is_some()
            && (link.item.is_none() || link.pull_request().is_some_and(PullRequest::is_open))
    };
    if of_thread(connection, thread_id)?.iter().any(may_be_open) {
        return Ok(None);
    }
    threads::last_pull_request_closed_at(connection, thread_id)
}

/// Publishes a Thread's links to the Environment index, and the badge on its `git_status` record.
fn publish(tx: &mut WriteTx<'_>, thread_id: &ThreadId, now: Timestamp) -> rusqlite::Result<()> {
    let links = of_thread(tx, thread_id)?;
    git_status::set_pull_request(tx, thread_id.as_str(), badge(&links), now)?;
    if links.is_empty() {
        return environment_index::delete(tx, THREAD_LINKS_RECORD_KIND, thread_id.as_str(), now);
    }
    let mut record = ThreadLinksRecord::default();
    for link in links {
        let Reference {
            repository,
            kind,
            number,
        } = &link.reference;
        let repository = repository.to_string();
        let number = *number;
        let url = link.reference.url();
        match kind {
            LinkKind::PullRequest => {
                let found = link.pull_request().cloned();
                let readiness = found.as_ref().and_then(|found| found.readiness.clone());
                record.pull_requests.push(PullRequestCard {
                    url: found.as_ref().map_or(url, |found| found.url.clone()),
                    repository,
                    number,
                    owned: link.owned_since.is_some(),
                    title: found.as_ref().map(|found| found.title.clone()),
                    state: found.map(|found| found.state),
                    review_decision: readiness.as_ref().and_then(|it| it.review_decision),
                    mergeability: readiness.as_ref().map(|it| it.mergeability),
                    failing_checks: readiness.map(|it| it.failing_checks).unwrap_or_default(),
                });
            }
            LinkKind::Issue => {
                let found = match &link.item {
                    Some(Item::Issue(issue)) => Some(issue),
                    _ => None,
                };
                record.issues.push(IssueCard {
                    url: found.as_ref().map_or(url, |found| found.url.clone()),
                    repository,
                    number,
                    title: found.map(|issue| issue.title.clone()),
                    state: found.map(|issue| issue.state),
                });
            }
        }
    }
    let record = IndexRecord {
        kind: THREAD_LINKS_RECORD_KIND.to_owned(),
        key: thread_id.as_str().to_owned(),
        value: serde_json::to_value(record).expect("a ThreadLinksRecord serializes to JSON"),
    };
    if environment_index::upsert(tx, &record, now)?.is_err() {
        tracing::error!(%thread_id, "the Thread has too many links for the Environment index");
    }
    Ok(())
}

/// The pull request that stands for a Thread: one from its branch before one that it only owns, and
/// an open one before a closed one. One that is there for context alone never does.
fn badge(links: &[StoredLink]) -> Option<PullRequestBadge> {
    links
        .iter()
        .filter(|link| link.is_on_branch || link.owned_since.is_some())
        .filter_map(|link| Some((link, link.pull_request()?)))
        .max_by_key(|(link, found)| (link.is_on_branch, found.is_open(), link.id))
        .map(|(_, found)| PullRequestBadge {
            number: found.number,
            state: found.state,
        })
}

/// Removes everything about a Thread's links. The Thread goes too.
pub(super) fn delete_by_thread(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    tx.prepare_cached("DELETE FROM thread_links WHERE thread_id = ?1")?
        .execute([thread_id.as_str()])?;
    environment_index::delete(tx, THREAD_LINKS_RECORD_KIND, thread_id.as_str(), now)
}

/// A Thread that the forge can be asked about, because it is on a branch or has links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// The Thread.
    pub thread_id: ThreadId,
    /// The directory that it works in.
    pub cwd: String,
    /// The path of its Project's repository, if it is in a Project.
    pub project_path: Option<String>,
    /// The branch that it is on, if it is on one.
    pub branch: Option<String>,
    /// Whether it has a Turn, or waits on the user in one.
    pub is_active: bool,
    /// Whether it is archived with pull requests that have all closed. Nothing about it is of use
    /// any more.
    pub is_over: bool,
    /// The last of its links, or 0.
    pub newest_link: i64,
}

/// Every [`Target`], in the order that the Threads were created in.
pub fn targets(connection: &Connection) -> rusqlite::Result<Vec<Target>> {
    let open = [PullRequestState::Open, PullRequestState::Draft];
    let active = [ThreadState::Working, ThreadState::WaitingOnUser];
    connection
        .prepare_cached(
            "SELECT * FROM (
                 SELECT threads.id, threads.cwd, projects.path,
                     git_status.value ->> '$.branch' AS branch,
                     threads.state IN (?1, ?2),
                     threads.archived_at IS NOT NULL
                         AND ifnull(max(thread_links.kind = ?3), 0)
                         AND NOT max(thread_links.kind = ?3 AND (
                             thread_links.item IS NULL
                             OR ifnull(thread_links.item -> '$.state', '') IN (?4, ?5)
                         )),
                     ifnull(max(thread_links.id), 0) AS newest_link
                 FROM threads
                 LEFT JOIN projects ON projects.id = threads.project_id
                 LEFT JOIN index_records AS git_status
                     ON git_status.kind = ?6 AND git_status.key = threads.id
                 LEFT JOIN thread_links ON thread_links.thread_id = threads.id
                 GROUP BY threads.position ORDER BY threads.position
             )
             WHERE branch IS NOT NULL OR newest_link > 0",
        )?
        .query_map(
            params![
                json::encode(&active[0])?,
                json::encode(&active[1])?,
                json::encode(&LinkKind::PullRequest)?,
                json::encode(&open[0])?,
                json::encode(&open[1])?,
                GIT_STATUS_RECORD_KIND,
            ],
            |row| {
                Ok(Target {
                    thread_id: ThreadId::new(row.get::<_, String>(0)?),
                    cwd: row.get(1)?,
                    project_path: row.get(2)?,
                    branch: row.get(3)?,
                    is_active: row.get(4)?,
                    is_over: row.get(5)?,
                    newest_link: row.get(6)?,
                })
            },
        )?
        .collect()
}

fn decode(row: &Row<'_>) -> rusqlite::Result<StoredLink> {
    let repository: String = row.get(1)?;
    Ok(StoredLink {
        id: row.get(0)?,
        reference: Reference {
            repository: Repository::parse(&repository)
                .ok_or_else(|| rusqlite::Error::InvalidColumnType(1, repository, Type::Text))?,
            kind: json::get(row, 2)?,
            number: row.get(3).map(from_sql)?,
        },
        is_linked: row.get(4)?,
        is_on_branch: row.get(5)?,
        owned_since: get_optional_timestamp(row, 6)?,
        item: json::get_optional(row, 7)?,
    })
}
