//! Projects: git repository lifecycle, cwd resolution via `git rev-parse --git-common-dir`,
//! remote URL normalization, and missing/restored directory tracking.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use stead_protocol::Timestamp;
use stead_protocol::project::{Project, ProjectId};
use stead_protocol::request::{
    ErrorCode, MAX_TITLE_LEN, Outcome, RequestBody, RequestError, ResponseBody,
};
use stead_protocol::server::DedupeKey;

use crate::connections::Clock;
use crate::database::projects::RemoteUpdate;
use crate::database::{Database, WriteTx, dedupe, projects as db_projects, threads as db_threads};
use crate::profile::{ProfileSource, expand_home};
use crate::settings::files::SettingsFiles;
use crate::settings::sections::ProjectClones;
use crate::settings::watch::SettingsReloader;
use crate::threads::{check_text, fresh_id, refuse};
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
    /// The clones under way.
    pub clones: Arc<Clones>,
    /// Held off while a clone or a change to `steady.toml` is under way.
    pub upgrader: Arc<Upgrader>,
}

/// The `project_clone` requests under way. A repeat of one, on another connection, waits for it
/// and gets its outcome.
#[derive(Default)]
pub struct Clones {
    under_way: Mutex<HashSet<DedupeKey>>,
    ended: Condvar,
    stopping: AtomicBool,
}

impl Clones {
    /// Cuts short every clone, those that begin later too, because Steady is stopping. None
    /// records its outcome, so the client's next try clones again.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
    }

    fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    fn begin(&self, key: DedupeKey) -> Cloning<'_> {
        let under_way = self
            .under_way
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.ended
            .wait_while(under_way, |under_way| under_way.contains(&key))
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key);
        Cloning { clones: self, key }
    }
}

/// One of the [`Clones`], until it is dropped.
struct Cloning<'a> {
    clones: &'a Clones,
    key: DedupeKey,
}

impl Drop for Cloning<'_> {
    fn drop(&mut self) {
        self.clones
            .under_way
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
        self.clones.ended.notify_all();
    }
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
                // What can have changed while no Steady ran.
                let caught_up =
                    refresh_remotes(&database, clock()).and_then(|()| link_threads(&database));
                if let Err(error) = caught_up {
                    tracing::warn!(%error, "cannot catch up with the Projects' repositories");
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

/// Links every Thread that is in no Project to the one its directory is in, if there is one. A
/// Thread that is created from now on finds its Project itself.
fn link_threads(database: &Database) -> rusqlite::Result<()> {
    let (paths, unlinked) = database.read(|connection| {
        Ok((
            db_projects::paths(connection)?,
            db_threads::unlinked(connection)?,
        ))
    })?;
    if paths.is_empty() {
        return Ok(());
    }
    // Many Threads share a directory, and git runs once for each.
    let mut repos = BTreeMap::new();
    let mut inside = Vec::new();
    for (thread_id, cwd) in unlinked {
        let repo = repos.entry(cwd).or_insert_with_key(|cwd| {
            let dir = Path::new(cwd);
            let repo = dir.is_dir().then(|| git::resolve_repo(dir).ok()).flatten();
            repo.filter(|repo| paths.contains(repo))
        });
        if let Some(repo) = repo {
            inside.push((thread_id, repo.clone()));
        }
    }
    if inside.is_empty() {
        return Ok(());
    }
    database.write(move |tx| {
        for (thread_id, repo) in &inside {
            db_threads::link_to_project_at(tx, thread_id, repo)?;
        }
        Ok(())
    })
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
    let outcome = ctx.database.write(move |tx| {
        dedupe::once(tx, &key, now, |tx| {
            let prepared = match prepared {
                Ok(prepared) => prepared,
                Err(error) => return Ok(Outcome::Error(error)),
            };
            match insert_project(tx, prepared, title, now)? {
                Ok(project) => Ok(Outcome::Result(ResponseBody::ProjectAdded { project })),
                Err(exists) => Ok(exists),
            }
        })
    })?;
    if matches!(outcome, Outcome::Result(ResponseBody::ProjectAdded { .. })) {
        refresh_live_settings(ctx);
        link_threads(&ctx.database)?;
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
    // An upgrade would cut it short.
    let _holding_off = ctx.upgrader.hold_off();
    let _cloning = ctx.clones.begin(key);
    if let Some(recorded) = ctx
        .database
        .write(move |tx| dedupe::current(tx, &key, now))?
    {
        return Ok(recorded);
    }

    let known = ctx.database.read(db_projects::paths)?;
    let attempt = fresh_id(now)?.to_string();
    let cloned = check_optional_title(title.as_deref())
        .and_then(|()| clone_target(&ctx.profiles, &source, destination.as_deref()))
        .and_then(|(url, target)| {
            check_vacant(&target, &known)?;
            let home = (ctx.profiles.variables)("HOME");
            let request = key.client_request_id.to_string();
            let is_stopping = || ctx.clones.is_stopping();
            git::clone(
                &url,
                &target,
                home.as_deref(),
                &request,
                &attempt,
                &is_stopping,
            )
            .map_err(|reason| refusal(ErrorCode::CloneFailed, reason))?;
            prepare_existing_repo(&target.to_string_lossy())
        });
    if let Err(error) = &cloned
        && ctx.clones.is_stopping()
    {
        return Ok(Outcome::Error(error.clone()));
    }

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
    if matches!(outcome, Outcome::Result(ResponseBody::ProjectCloned { .. })) {
        refresh_live_settings(ctx);
    }
    Ok(outcome)
}

/// The URL that `source` stands for, and the directory to clone it into.
fn clone_target(
    profiles: &ProfileSource,
    source: &str,
    destination: Option<&str>,
) -> Result<(String, PathBuf), RequestError> {
    let spec = git::parse_clone_source(source).ok_or_else(|| {
        refusal(
            ErrorCode::InvalidCloneSource,
            "expected a git remote URL or `owner/repo` shorthand",
        )
    })?;
    if let Some(destination) = destination {
        let target = PathBuf::from(destination);
        if !target.is_absolute() {
            return Err(refusal(
                ErrorCode::InvalidProjectPath,
                "the clone destination must be an absolute path",
            ));
        }
        return Ok((spec.url, target));
    }
    let settings = profiles.settings.current();
    let clone_dir = settings.get::<ProjectClones>().clone_dir.as_deref();
    let clone_dir = clone_dir
        .filter(|dir| !dir.trim().is_empty())
        .ok_or_else(|| {
            refusal(
                ErrorCode::CloneFailed,
                "set `project.clone_dir` in steady.toml or provide a destination",
            )
        })?;
    let clone_dir = expand_home(clone_dir, &profiles.variables);
    if !clone_dir.is_absolute() {
        return Err(refusal(
            ErrorCode::InvalidProjectPath,
            "`project.clone_dir` must be an absolute path",
        ));
    }
    Ok((spec.url, clone_dir.join(&spec.repo_name)))
}

/// Refuses to clone into `target` when something is there, or when one of the `known` Projects
/// has its repository there, even if that is missing now. It makes the directory `target` goes in.
fn check_vacant(target: &Path, known: &BTreeSet<String>) -> Result<(), RequestError> {
    let failed = |message: String| refusal(ErrorCode::CloneFailed, message);
    let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
        return Err(failed(
            "the destination isn't the path of a directory".to_owned(),
        ));
    };
    fs::create_dir_all(parent).map_err(|error| {
        failed(format!(
            "cannot create clone directory `{}`: {error}",
            parent.display()
        ))
    })?;
    let parent = fs::canonicalize(parent)
        .map_err(|error| failed(format!("cannot read `{}`: {error}", parent.display())))?;
    let path = parent.join(name);
    if path.to_str().is_some_and(|path| known.contains(path)) {
        return Err(refusal(
            ErrorCode::ProjectExists,
            format!("a Project already exists at `{}`", path.display()),
        ));
    }
    // A link that leads nowhere is something too.
    if target.symlink_metadata().is_ok() {
        return Err(failed(format!(
            "destination `{}` already exists",
            target.display()
        )));
    }
    Ok(())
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
        let mut last_error = None;
        for _ in 0..MOVE_CAS_ATTEMPTS {
            let rewrite = ctx.settings.text().and_then(|(base, text)| {
                if text.is_empty() {
                    Ok(None)
                } else {
                    files.rename_project(&base, &old_project.path, &prepared.path)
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
    let moved = ctx.database.write(move |tx| {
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
    });

    // Also when the database failed, which leaves the Project where it was.
    if !matches!(
        moved,
        Ok(Outcome::Result(ResponseBody::ProjectMoved { .. }))
    ) && let Some(revision) = rewrote_settings
        && let Err(error) = files.rename_project(&revision, &prepared.path, &old_project.path)
    {
        tracing::error!(
            message = error.message,
            "cannot put a Project's overrides back"
        );
    }
    drop(files);
    let outcome = moved?;

    if matches!(outcome, Outcome::Result(ResponseBody::ProjectMoved { .. })) {
        refresh_live_settings(ctx);
        link_threads(&ctx.database)?;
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
    title
        .and_then(|title| check_text(title, MAX_TITLE_LEN, "title", ErrorCode::InvalidTitle))
        .map_or(Ok(()), Err)
}

/// A [`RequestError`].
fn refusal(code: ErrorCode, message: impl Into<String>) -> RequestError {
    RequestError {
        code,
        message: message.into(),
    }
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
