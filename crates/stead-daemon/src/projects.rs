//! Projects: git repository lifecycle, cwd resolution via `git rev-parse --git-common-dir`,
//! remote URL normalization, and missing/restored directory tracking.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use stead_protocol::project::{Project, ProjectId};
use stead_protocol::request::{
    ErrorCode, MAX_TITLE_LEN, Outcome, RequestBody, RequestError, ResponseBody,
};
use stead_protocol::server::DedupeKey;
use stead_protocol::thread_log::ThreadId;
use stead_protocol::{Timestamp, Ulid};

use crate::connections::Clock;
use crate::database::projects::RemoteUpdate;
use crate::database::{Database, WriteTx, dedupe, projects as db_projects, threads as db_threads};
use crate::profile::ProfileSource;
use crate::random;
use crate::settings::files::SettingsFiles;
use crate::settings::sections::ProjectClones;
use crate::settings::watch::SettingsReloader;
use crate::upgrade::Upgrader;

pub mod git;

/// How often the background monitor checks whether any registered Project's directory vanished
/// or returned.
const MONITOR_INTERVAL: Duration = Duration::from_secs(1);

/// How many times `project_move` retries an internal `steady.toml` CAS rewrite after an external
/// edit races with it.
const MOVE_CAS_ATTEMPTS: usize = 3;

/// What the mutating Project requests reach Steady through.
#[derive(Clone)]
pub struct ProjectContext {
    /// The database.
    pub database: Arc<Database>,
    /// `steady.toml` and the secret store.
    pub settings: Arc<SettingsFiles>,
    /// Live settings and environment variables.
    pub profiles: ProfileSource,
    /// Wakes the settings watcher after Project changes.
    pub settings_reloader: SettingsReloader,
    /// Has one `project_clone` run at a time, so that a repeat of one waits for the clone under
    /// way and gets its outcome.
    pub clone_lock: Arc<Mutex<()>>,
    /// Held off while a clone or a change to `steady.toml` is under way.
    pub upgrader: Arc<Upgrader>,
}

/// Whether [`answer`] handles this non-mutating request.
pub fn answers(body: &RequestBody) -> bool {
    matches!(
        body,
        RequestBody::ProjectList | RequestBody::ProjectResolve { .. }
    )
}

/// Whether [`handle`] applies this mutating request.
pub fn handles(body: &RequestBody) -> bool {
    matches!(
        body,
        RequestBody::ProjectAdd { .. }
            | RequestBody::ProjectClone { .. }
            | RequestBody::ProjectRename { .. }
            | RequestBody::ProjectMove { .. }
            | RequestBody::ProjectRemove { .. }
            | RequestBody::ProjectDelete { .. }
    )
}

/// Answers a non-mutating Project request (`project_list` or `project_resolve`).
pub fn answer(database: &Database, body: RequestBody, now: Timestamp) -> rusqlite::Result<Outcome> {
    match body {
        RequestBody::ProjectList => {
            reconcile(database, now)?;
            let projects = database.read(db_projects::all)?;
            Ok(Outcome::Result(ResponseBody::ProjectList { projects }))
        }
        RequestBody::ProjectResolve { cwd } => resolve(database, &cwd, now),
        _ => unreachable!("only a request that `answers` accepts gets here"),
    }
}

/// Whether [`handle`] can take so long, because it uses the network, that a session must not wait
/// for it.
pub fn is_slow(body: &RequestBody) -> bool {
    matches!(body, RequestBody::ProjectClone { .. })
}

/// Applies a mutating Project request and records its outcome for dedupe.
pub fn handle(
    ctx: &ProjectContext,
    key: DedupeKey,
    body: RequestBody,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    match body {
        RequestBody::ProjectAdd { path, title } => add(ctx, key, path, title, now),
        RequestBody::ProjectClone {
            source,
            destination,
            title,
        } => clone_project(ctx, key, source, destination, title, now),
        RequestBody::ProjectRename { project_id, title } => {
            rename(&ctx.database, key, project_id, title, now)
        }
        RequestBody::ProjectMove { project_id, path } => {
            move_project(ctx, key, project_id, path, now)
        }
        RequestBody::ProjectRemove { project_id, force } => {
            remove(ctx, key, project_id, force, now)
        }
        RequestBody::ProjectDelete {
            project_id,
            confirm,
        } => delete(ctx, key, project_id, confirm, now),
        _ => unreachable!("only a request that `handles` accepts gets here"),
    }
}

/// Reconciles every persisted Project against disk on startup, ensures each has its `project`
/// record published in the Environment index, and returns all known repository paths for
/// `SettingsFiles::set_projects`.
pub fn sync_startup(database: &Database, now: Timestamp) -> rusqlite::Result<BTreeSet<String>> {
    let projects = database.read(db_projects::all)?;
    if projects.is_empty() {
        return Ok(BTreeSet::new());
    }
    let updates: Vec<_> = projects
        .into_iter()
        .map(|project| {
            let now_missing = !Path::new(&project.path).is_dir();
            let remote = if project.missing && !now_missing {
                Some(git::remote_url(Path::new(&project.path)))
            } else {
                None
            };
            (project, now_missing, remote)
        })
        .collect();
    database.write(move |tx| {
        for (project, now_missing, remote) in updates {
            let remote = match &remote {
                Some(url) => RemoteUpdate::Replace(url.as_deref()),
                None => RemoteUpdate::Keep,
            };
            db_projects::update_presence(tx, &project.id, &project.path, now_missing, remote, now)?;
        }
        db_projects::paths(tx)
    })
}

/// Checks every persisted Project against disk and transitions any vanished or returned
/// directory between missing and present, publishing updated Environment index records.
/// Performs no write transaction when nothing changed.
pub fn reconcile(database: &Database, now: Timestamp) -> rusqlite::Result<()> {
    let projects = database.read(db_projects::all)?;
    let mut changed = Vec::new();
    for project in projects {
        let now_missing = !Path::new(&project.path).is_dir();
        if now_missing != project.missing {
            let remote = if !now_missing {
                Some(git::remote_url(Path::new(&project.path)))
            } else {
                None
            };
            changed.push((project.id, project.path, now_missing, remote));
        }
    }
    if changed.is_empty() {
        return Ok(());
    }
    database.write(move |tx| {
        for (project_id, expected_path, now_missing, remote) in changed {
            let remote = match &remote {
                Some(url) => RemoteUpdate::Replace(url.as_deref()),
                None => RemoteUpdate::Keep,
            };
            db_projects::update_presence(
                tx,
                &project_id,
                &expected_path,
                now_missing,
                remote,
                now,
            )?;
        }
        Ok(())
    })
}

/// Reads the remote URL of every Project that is present again, since its remotes can have changed
/// since it was added.
fn refresh_remotes(database: &Database, now: Timestamp) -> rusqlite::Result<()> {
    for project in database.read(db_projects::all)? {
        let path = Path::new(&project.path);
        if !path.is_dir() {
            continue;
        }
        let remote = git::remote_url(path);
        if remote != project.remote_url {
            database.write(move |tx| {
                let remote = RemoteUpdate::Replace(remote.as_deref());
                db_projects::update_presence(tx, &project.id, &project.path, false, remote, now)
            })?;
        }
    }
    Ok(())
}

/// Watches registered Projects' directories for vanishing and reappearing until dropped.
pub struct Monitor {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    /// Starts the background monitor thread.
    pub fn start(database: Arc<Database>, clock: Clock) -> io::Result<Self> {
        let (stop, stopped) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("steady-projects".to_owned())
            .spawn(move || {
                if let Err(error) = refresh_remotes(&database, clock()) {
                    tracing::warn!(%error, "cannot refresh the Projects' remote URLs");
                }
                loop {
                    match stopped.recv_timeout(MONITOR_INTERVAL) {
                        Err(RecvTimeoutError::Timeout) => {}
                        Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
                    }
                    if let Err(error) = reconcile(&database, clock()) {
                        tracing::warn!(%error, "cannot reconcile Project directories");
                    }
                }
            })?;
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
        })
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn resolve(database: &Database, cwd: &str, now: Timestamp) -> rusqlite::Result<Outcome> {
    let path = Path::new(cwd);
    if !path.is_absolute() || !path.is_dir() {
        return Ok(refuse(
            ErrorCode::InvalidCwd,
            "the cwd isn't an absolute path to a directory",
        ));
    }
    let Ok(repo_path) = git::resolve_repo(path) else {
        return Ok(Outcome::Result(ResponseBody::ProjectResolved {
            project: None,
        }));
    };
    let project = database.read(|connection| db_projects::by_path(connection, &repo_path))?;
    let project = match project {
        Some(project) if project.missing => {
            let remote = git::remote_url(Path::new(&repo_path));
            let id = project.id.clone();
            let path = project.path.clone();
            database.write(move |tx| {
                db_projects::update_presence(
                    tx,
                    &id,
                    &path,
                    false,
                    RemoteUpdate::Replace(remote.as_deref()),
                    now,
                )
            })?
        }
        other => other,
    };
    Ok(Outcome::Result(ResponseBody::ProjectResolved { project }))
}

struct PreparedRepo {
    path: String,
    remote_url: Option<String>,
}

fn prepare_existing_repo(path: &str) -> Result<PreparedRepo, RequestError> {
    let dir = Path::new(path);
    if !dir.is_absolute() || !dir.is_dir() {
        return Err(RequestError {
            code: ErrorCode::InvalidProjectPath,
            message: "the path isn't an absolute path to an existing directory".to_owned(),
        });
    }
    let repo_path = git::resolve_repo(dir).map_err(resolve_error)?;
    let remote_url = git::remote_url(Path::new(&repo_path));
    Ok(PreparedRepo {
        path: repo_path,
        remote_url,
    })
}

/// Inserts a new Project if no Project already exists at `prepared.path`, returning the created
/// Project or a `ProjectExists` refusal.
fn insert_project(
    tx: &mut WriteTx<'_>,
    prepared: PreparedRepo,
    title: Option<String>,
    now: Timestamp,
) -> rusqlite::Result<Result<Project, Outcome>> {
    if db_projects::by_path(tx, &prepared.path)?.is_some() {
        return Ok(Err(project_exists(&prepared.path)));
    }
    let project = Project {
        id: ProjectId::new(fresh_id(now)?.to_string()),
        path: prepared.path,
        title,
        found_by_root: false,
        missing: false,
        remote_url: prepared.remote_url,
    };
    db_projects::create(tx, &project, now)?;
    Ok(Ok(project))
}

/// Finds unlinked Threads whose working directory resolves to `repo_path` (including Worktrees),
/// running outside the write transaction so git never blocks the SQLite writer.
fn matching_unlinked_threads(
    database: &Database,
    repo_path: &str,
) -> rusqlite::Result<Vec<ThreadId>> {
    let candidates = database.read(db_threads::unlinked)?;
    // Many Threads share a directory, and git runs once for each.
    let mut is_inside = BTreeMap::new();
    Ok(candidates
        .into_iter()
        .filter(|(_, cwd)| {
            *is_inside.entry(cwd.clone()).or_insert_with(|| {
                let dir = Path::new(cwd);
                dir.is_dir() && git::resolve_repo(dir).is_ok_and(|repo| repo == repo_path)
            })
        })
        .map(|(thread_id, _)| thread_id)
        .collect())
}

fn add(
    ctx: &ProjectContext,
    key: DedupeKey,
    path: String,
    title: Option<String>,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let prepared =
        check_optional_title(title.as_deref()).and_then(|()| prepare_existing_repo(&path));
    let to_link = match &prepared {
        Ok(repo) => matching_unlinked_threads(&ctx.database, &repo.path)?,
        Err(_) => Vec::new(),
    };
    let outcome = ctx.database.write(move |tx| {
        dedupe::once(tx, &key, now, |tx| {
            let prepared = match prepared {
                Ok(prepared) => prepared,
                Err(error) => return Ok(Outcome::Error(error)),
            };
            match insert_project(tx, prepared, title, now)? {
                Ok(project) => {
                    if !to_link.is_empty() {
                        db_threads::link_to_project(tx, &to_link, &project.id)?;
                    }
                    Ok(Outcome::Result(ResponseBody::ProjectAdded { project }))
                }
                Err(exists) => Ok(exists),
            }
        })
    })?;
    if matches!(outcome, Outcome::Result(ResponseBody::ProjectAdded { .. })) {
        refresh_live_settings(ctx);
    }
    Ok(outcome)
}

fn clone_project(
    ctx: &ProjectContext,
    key: DedupeKey,
    source: String,
    destination: Option<String>,
    title: Option<String>,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let _holding_off = ctx.upgrader.hold_off();
    let cloning = ctx
        .clone_lock
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(recorded) = ctx
        .database
        .write(move |tx| dedupe::current(tx, &key, now))?
    {
        return Ok(recorded);
    }

    let cloned = prepare_and_clone(
        &ctx.database,
        &ctx.profiles,
        &source,
        destination.as_deref(),
        title.as_deref(),
    )?;

    let outcome = ctx.database.write(move |tx| {
        dedupe::once(tx, &key, now, |tx| {
            let prepared = match cloned {
                Ok(prepared) => prepared,
                Err(error) => return Ok(Outcome::Error(error)),
            };
            match insert_project(tx, prepared, title, now)? {
                Ok(project) => Ok(Outcome::Result(ResponseBody::ProjectCloned { project })),
                Err(exists) => Ok(exists),
            }
        })
    })?;
    drop(cloning);
    if matches!(outcome, Outcome::Result(ResponseBody::ProjectCloned { .. })) {
        refresh_live_settings(ctx);
    }
    Ok(outcome)
}

fn prepare_and_clone(
    database: &Database,
    profiles: &ProfileSource,
    source: &str,
    destination: Option<&str>,
    title: Option<&str>,
) -> rusqlite::Result<Result<PreparedRepo, RequestError>> {
    if let Err(error) = check_optional_title(title) {
        return Ok(Err(error));
    }
    let Some(spec) = git::parse_clone_source(source) else {
        return Ok(Err(RequestError {
            code: ErrorCode::InvalidCloneSource,
            message: "expected a git remote URL or `owner/repo` shorthand".to_owned(),
        }));
    };
    let settings = profiles.settings.current();
    let home = (profiles.variables)("HOME");
    let target = match destination {
        Some(dest) => {
            let path = PathBuf::from(dest);
            if !path.is_absolute() {
                return Ok(Err(RequestError {
                    code: ErrorCode::InvalidProjectPath,
                    message: "the clone destination must be an absolute path".to_owned(),
                }));
            }
            path
        }
        None => {
            let Some(clone_dir) = settings
                .get::<ProjectClones>()
                .clone_dir
                .as_deref()
                .filter(|dir| !dir.trim().is_empty())
            else {
                return Ok(Err(RequestError {
                    code: ErrorCode::CloneFailed,
                    message: "set `project.clone_dir` in steady.toml or provide a destination"
                        .to_owned(),
                }));
            };
            let base = expand_home(clone_dir, home.as_deref());
            if !base.is_absolute() {
                return Ok(Err(RequestError {
                    code: ErrorCode::InvalidProjectPath,
                    message: "`project.clone_dir` must be an absolute path".to_owned(),
                }));
            }
            base.join(&spec.repo_name)
        }
    };

    if target.exists() {
        if let Ok(repo_path) = git::resolve_repo(&target)
            && database
                .read(|connection| db_projects::by_path(connection, &repo_path))?
                .is_some()
        {
            return Ok(Err(RequestError {
                code: ErrorCode::ProjectExists,
                message: format!("a Project already exists at `{repo_path}`"),
            }));
        }
        return Ok(Err(RequestError {
            code: ErrorCode::CloneFailed,
            message: format!("destination `{}` already exists", target.display()),
        }));
    }

    if let Some(parent) = target.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            return Ok(Err(RequestError {
                code: ErrorCode::CloneFailed,
                message: format!(
                    "cannot create clone directory `{}`: {error}",
                    parent.display()
                ),
            }));
        }
        if let Ok(canonical_parent) = fs::canonicalize(parent)
            && let Some(name) = target.file_name()
            && let Some(candidate) = canonical_parent.join(name).to_str()
            && database
                .read(|connection| db_projects::by_path(connection, candidate))?
                .is_some()
        {
            return Ok(Err(RequestError {
                code: ErrorCode::ProjectExists,
                message: format!("a Project already exists at `{candidate}`"),
            }));
        }
    }

    if let Err(message) = git::clone(&spec.url, &target, home.as_deref()) {
        return Ok(Err(RequestError {
            code: ErrorCode::CloneFailed,
            message,
        }));
    }
    let repo_path = match git::resolve_repo(&target) {
        Ok(path) => path,
        Err(error) => return Ok(Err(resolve_error(error))),
    };
    let remote_url = git::remote_url(Path::new(&repo_path));
    Ok(Ok(PreparedRepo {
        path: repo_path,
        remote_url,
    }))
}

fn expand_home(path: &str, home: Option<&OsStr>) -> PathBuf {
    let home_dir = || PathBuf::from(home.unwrap_or_default());
    match path.strip_prefix('~') {
        Some("") => home_dir(),
        Some(rest) if rest.starts_with('/') => home_dir().join(&rest[1..]),
        _ => path.into(),
    }
}

fn rename(
    database: &Database,
    key: DedupeKey,
    project_id: ProjectId,
    title: Option<String>,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let check = check_optional_title(title.as_deref());
    database.write(move |tx| {
        dedupe::once(tx, &key, now, |tx| {
            if let Err(error) = check {
                return Ok(Outcome::Error(error));
            }
            match db_projects::rename(tx, &project_id, title.as_deref(), now)? {
                Some(project) => Ok(Outcome::Result(ResponseBody::ProjectRenamed { project })),
                None => Ok(unknown_project()),
            }
        })
    })
}

fn move_project(
    ctx: &ProjectContext,
    key: DedupeKey,
    project_id: ProjectId,
    path: String,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let _moving = ctx.upgrader.hold_off();
    let files = ctx.settings.change();
    if let Some(recorded) = ctx
        .database
        .write(move |tx| dedupe::current(tx, &key, now))?
    {
        return Ok(recorded);
    }

    let existing = ctx
        .database
        .read(|connection| db_projects::get(connection, &project_id))?;
    let Some(old_project) = existing else {
        return record_outcome(&ctx.database, key, now, unknown_project());
    };

    let prepared = match prepare_existing_repo(&path) {
        Ok(prepared) => prepared,
        Err(error) => return record_outcome(&ctx.database, key, now, Outcome::Error(error)),
    };

    let conflict = ctx
        .database
        .read(|connection| db_projects::by_path(connection, &prepared.path))?;
    if let Some(other) = conflict
        && other.id != project_id
    {
        return record_outcome(&ctx.database, key, now, project_exists(&prepared.path));
    }

    let mut rewrote_settings = None;
    if prepared.path != old_project.path {
        let mut next_projects = ctx.database.read(db_projects::paths)?;
        next_projects.remove(&old_project.path);
        next_projects.insert(prepared.path.clone());
        let mut last_error = None;
        for _ in 0..MOVE_CAS_ATTEMPTS {
            let rewrite = ctx.settings.text().and_then(|(base, text)| {
                if text.is_empty() {
                    Ok(None)
                } else {
                    files.rename_project(&base, &old_project.path, &prepared.path, &next_projects)
                }
            });
            match rewrite {
                Ok(revision) => {
                    rewrote_settings = revision;
                    last_error = None;
                    break;
                }
                Err(error) if error.code == ErrorCode::SettingsConflict => {
                    last_error = Some(error);
                }
                Err(error) => {
                    return record_outcome(&ctx.database, key, now, Outcome::Error(error));
                }
            }
        }
        if let Some(error) = last_error {
            // Do not permanently poison dedupe on a transient external settings write conflict.
            return Ok(Outcome::Error(error));
        }
    }

    let new_path = prepared.path.clone();
    let new_remote = prepared.remote_url.clone();
    let outcome = ctx.database.write(move |tx| {
        dedupe::once(tx, &key, now, |tx| {
            if let Some(other) = db_projects::by_path(tx, &new_path)?
                && other.id != project_id
            {
                return Ok(project_exists(&new_path));
            }
            match db_projects::set_path(tx, &project_id, &new_path, new_remote.as_deref(), now)? {
                Some(project) => Ok(Outcome::Result(ResponseBody::ProjectMoved { project })),
                None => Ok(unknown_project()),
            }
        })
    })?;

    if !matches!(outcome, Outcome::Result(ResponseBody::ProjectMoved { .. }))
        && let Some(revision) = rewrote_settings
    {
        let current_projects = ctx.database.read(db_projects::paths)?;
        let _ = files.rename_project(
            &revision,
            &prepared.path,
            &old_project.path,
            &current_projects,
        );
    }
    drop(files);

    if matches!(outcome, Outcome::Result(ResponseBody::ProjectMoved { .. })) {
        refresh_live_settings(ctx);
    }
    Ok(outcome)
}

fn remove(
    ctx: &ProjectContext,
    key: DedupeKey,
    project_id: ProjectId,
    force: bool,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let outcome = ctx.database.write(move |tx| {
        dedupe::once(tx, &key, now, |tx| {
            if db_projects::get(tx, &project_id)?.is_none() {
                return Ok(unknown_project());
            }
            let thread_count = db_threads::count_by_project(tx, &project_id)?;
            if thread_count > 0 && !force {
                return Ok(refuse(
                    ErrorCode::ProjectHasThreads,
                    &format!(
                        "the Project still has {thread_count} Thread(s); pass `force: true` to \
                         remove it anyway or use `project_delete` to delete them"
                    ),
                ));
            }
            db_projects::remove(tx, &project_id, now)?;
            Ok(Outcome::Result(ResponseBody::ProjectRemoved))
        })
    })?;
    if matches!(outcome, Outcome::Result(ResponseBody::ProjectRemoved)) {
        refresh_live_settings(ctx);
    }
    Ok(outcome)
}

fn delete(
    ctx: &ProjectContext,
    key: DedupeKey,
    project_id: ProjectId,
    confirm: bool,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let refusal = (!confirm).then(|| RequestError {
        code: ErrorCode::ConfirmationRequired,
        message: "deleting a Project permanently deletes its Threads; set `confirm` to true"
            .to_owned(),
    });
    let outcome = ctx.database.write(move |tx| {
        dedupe::once(tx, &key, now, |tx| {
            if let Some(error) = refusal {
                return Ok(Outcome::Error(error));
            }
            match db_projects::delete_with_threads(tx, &project_id, now)? {
                Some(deleted_threads) => Ok(Outcome::Result(ResponseBody::ProjectDeleted {
                    deleted_threads,
                })),
                None => Ok(unknown_project()),
            }
        })
    })?;
    if matches!(
        outcome,
        Outcome::Result(ResponseBody::ProjectDeleted { .. })
    ) {
        refresh_live_settings(ctx);
    }
    Ok(outcome)
}

fn record_outcome(
    database: &Database,
    key: DedupeKey,
    now: Timestamp,
    outcome: Outcome,
) -> rusqlite::Result<Outcome> {
    let recorded = outcome.clone();
    database.write(move |tx| dedupe::record(tx, &key, now, &recorded))?;
    Ok(outcome)
}

/// Applies `steady.toml` with the updated Project paths (already installed in `SettingsFiles` by
/// the commit hook) immediately in `LiveSettings` and wakes the watcher to refresh warnings.
fn refresh_live_settings(ctx: &ProjectContext) {
    ctx.profiles.settings.catch_up(&ctx.settings);
    ctx.settings_reloader.reload();
}

fn check_optional_title(title: Option<&str>) -> Result<(), RequestError> {
    let Some(title) = title else {
        return Ok(());
    };
    if title.trim().is_empty() || title.len() > MAX_TITLE_LEN {
        return Err(RequestError {
            code: ErrorCode::InvalidTitle,
            message: format!("a title can't be blank or longer than {MAX_TITLE_LEN} bytes"),
        });
    }
    Ok(())
}

fn resolve_error(error: git::ResolveError) -> RequestError {
    let code = match error {
        git::ResolveError::NotAGitRepository => ErrorCode::NotAGitRepository,
        git::ResolveError::Io(_) | git::ResolveError::NonUtf8Path(_) => {
            ErrorCode::InvalidProjectPath
        }
    };
    RequestError {
        code,
        message: error.to_string(),
    }
}

fn unknown_project() -> Outcome {
    refuse(ErrorCode::UnknownProject, "there is no such Project")
}

fn project_exists(path: &str) -> Outcome {
    refuse(
        ErrorCode::ProjectExists,
        &format!("a Project already exists at `{path}`"),
    )
}

fn refuse(code: ErrorCode, message: &str) -> Outcome {
    Outcome::Error(RequestError {
        code,
        message: message.to_owned(),
    })
}

fn fresh_id(now: Timestamp) -> rusqlite::Result<Ulid> {
    random::ulid(now).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}
