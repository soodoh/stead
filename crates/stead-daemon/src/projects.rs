//! Projects: git repository lifecycle, cwd resolution via `git rev-parse --git-common-dir`,
//! remote URL normalization, and missing/restored directory tracking.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use stead_protocol::Timestamp;
use stead_protocol::migration::{MISSING_PROJECT_PATH, MISSING_PROJECT_TITLE};
use stead_protocol::project::{Project, ProjectId, ProjectTrustDecision};
use stead_protocol::request::{
    ErrorCode, MAX_TITLE_LEN, Outcome, RequestBody, RequestError, ResponseBody,
};
use stead_protocol::server::DedupeKey;
use stead_protocol::settings::SettingsRevision;

use crate::connections::Clock;
use crate::database::open_requests::ResolvedBy;
use crate::database::projects::RemoteUpdate;
use crate::database::{Database, WriteTx, dedupe, projects as db_projects, threads as db_threads};
use crate::profile::{ProfileSource, Profiles, expand_home};
use crate::settings::files::{Changing, SettingsFiles};
use crate::settings::sections::{ProjectClones, ProjectRoot, ProjectRoots};
use crate::settings::watch::SettingsReloader;
use crate::threads::{check_text, fresh_id, refuse};
use crate::upgrade::Upgrader;

pub mod git;
pub mod roots;

/// How often the background monitor checks whether any registered Project's directory vanished
/// or returned.
const MONITOR_INTERVAL: Duration = Duration::from_secs(1);

/// Trailing debounce window for Project-root filesystem events.
const WATCH_DEBOUNCE: Duration = Duration::from_millis(100);

/// Maximum wait before flushing a continuous burst of filesystem events.
const MAX_WATCH_DEBOUNCE: Duration = Duration::from_millis(500);

/// Maximum number of queued monitor events drained per loop iteration so continuous bursts cannot
/// starve debounce flushing or reconciliation.
const MAX_DRAIN_BATCH: usize = 1024;

/// How long to wait before retrying a `.git` directory that was not yet a ready git repository.
const UNREADY_RETRY_INTERVAL: Duration = Duration::from_millis(200);

/// How many times Project mutations retry an internal `steady.toml` CAS rewrite after an external
/// edit races with it.
const SETTINGS_CAS_ATTEMPTS: usize = 3;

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
    /// The clones and new Threads under way.
    pub clones: Arc<Clones>,
    /// Held off while a clone or a change to `steady.toml` is under way.
    pub upgrader: Arc<Upgrader>,
}

/// The `project_clone` and `thread_create` requests under way. A repeat of one, on another
/// connection, waits for it and gets its outcome, and root discovery skips any active clone's
/// destination until the clone finishes registering its Project.
#[derive(Default)]
pub struct Clones {
    under_way: Mutex<HashSet<DedupeKey>>,
    targets: Mutex<HashMap<PathBuf, usize>>,
    ended: Condvar,
    stopping: AtomicBool,
}

impl Clones {
    /// Cuts short every clone and every Worktree that is being made, those that begin later too,
    /// because Steady is stopping. None records its outcome, so the client's next try starts
    /// again.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
    }

    /// Whether Steady is stopping.
    pub(crate) fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// Whether a `project_clone` is currently writing or registering a repository at `path`.
    pub(crate) fn is_target(&self, path: &Path) -> bool {
        self.targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(path)
    }

    fn reserve_target(&self, target: PathBuf) -> CloneTarget<'_> {
        let mut targets = self.targets.lock().unwrap_or_else(PoisonError::into_inner);
        *targets.entry(target.clone()).or_insert(0) += 1;
        CloneTarget {
            clones: self,
            target,
        }
    }

    /// Waits for any earlier copy of the request `key`, and keeps later ones waiting until what it
    /// returns is dropped.
    pub(crate) fn begin(&self, key: DedupeKey) -> Cloning<'_> {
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

/// Keeps a canonical destination path hidden from Project-root discovery while `project_clone` is
/// cloning into it and inserting the Project.
struct CloneTarget<'a> {
    clones: &'a Clones,
    target: PathBuf,
}

impl Drop for CloneTarget<'_> {
    fn drop(&mut self) {
        let mut targets = self
            .clones
            .targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = targets.get_mut(&self.target) {
            *count -= 1;
            if *count == 0 {
                targets.remove(&self.target);
            }
        }
    }
}

/// One of the [`Clones`], until it is dropped.
pub(crate) struct Cloning<'a> {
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
        RequestBody::ProjectList
            | RequestBody::ProjectResolve { .. }
            | RequestBody::ProjectTrust { .. }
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
            | RequestBody::ProjectSetTrust { .. }
    )
}

/// Answers a non-mutating Project request (`project_list`, `project_resolve`, or `project_trust`).
pub fn answer(
    database: &Database,
    profiles: &Profiles,
    body: RequestBody,
    now: Timestamp,
    upgrader: &Upgrader,
) -> rusqlite::Result<Outcome> {
    match body {
        RequestBody::ProjectList => {
            reconcile(database, now, upgrader)?;
            let projects = database.read(db_projects::all)?;
            Ok(Outcome::Result(ResponseBody::ProjectList { projects }))
        }
        RequestBody::ProjectResolve { cwd } => resolve(database, &cwd, now, upgrader),
        RequestBody::ProjectTrust { project_id } => trust(database, profiles, &project_id),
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
        RequestBody::ProjectSetTrust {
            project_id,
            decision,
        } => set_trust(ctx, key, project_id, decision, now),
        _ => unreachable!("only a request that `handles` accepts gets here"),
    }
}

/// Checks every persisted Project against disk and transitions any vanished or returned
/// directory between missing and present, publishing updated Environment index records.
/// Performs no write transaction when nothing changed.
pub fn reconcile(database: &Database, now: Timestamp, upgrader: &Upgrader) -> rusqlite::Result<()> {
    let projects = database.read(db_projects::all)?;
    let mut changed = Vec::new();
    for project in projects {
        let now_missing = !Path::new(&project.path).is_dir();
        if now_missing != project.missing {
            let remote = if !now_missing {
                Some(git::remote_url_with_upgrader(
                    Path::new(&project.path),
                    Some(upgrader),
                ))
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
fn refresh_remotes(
    database: &Database,
    now: Timestamp,
    upgrader: &Upgrader,
) -> rusqlite::Result<()> {
    for project in database.read(db_projects::all)? {
        let path = Path::new(&project.path);
        if !path.is_dir() {
            continue;
        }
        let remote = git::remote_url_with_upgrader(path, Some(upgrader));
        if remote != project.remote_url {
            database.write(move |tx| {
                let remote = RemoteUpdate::Replace(remote.as_deref());
                db_projects::update_presence(tx, &project.id, &project.path, false, remote, now)
            })?;
        }
    }
    Ok(())
}

/// What wakes the background Projects monitor thread.
enum MonitorEvent {
    /// `steady.toml` reloaded (roots, depths, or excludes may have changed).
    SettingsChanged,
    /// A non-access filesystem event arrived from `notify`, carrying any removed or renamed
    /// paths whose watches may have been invalidated by the OS.
    WatchEvent { stale_paths: Vec<PathBuf> },
    /// `notify` signaled a rescan (`Flag::Rescan`) or emitted an error.
    RescanRequired,
    /// Stop the monitor thread.
    Stop,
}

/// Watches configured `[[projects.roots]]` for new or vanished repositories and polls persisted
/// Projects' directories for vanishing and reappearing until dropped.
pub struct Monitor {
    stop: Option<Sender<MonitorEvent>>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    /// Starts the background monitor thread using the platform's recommended `notify` watcher:
    /// scans configured `[[projects.roots]]` synchronously before returning, watches them down
    /// to `depth` with debouncing and overflow rescan, reacts to settings reloads, and polls
    /// persisted Projects for vanished/returned directories.
    pub fn start(
        database: Arc<Database>,
        clock: Clock,
        profiles: ProfileSource,
        settings_reloader: SettingsReloader,
        clones: Arc<Clones>,
        upgrader: Arc<Upgrader>,
    ) -> io::Result<Self> {
        Self::start_with_watcher(
            database,
            clock,
            profiles,
            settings_reloader,
            clones,
            upgrader,
            notify::recommended_watcher,
        )
    }

    /// Starts the background monitor thread with a caller-supplied `notify::Watcher` factory.
    pub fn start_with_watcher<W, F>(
        database: Arc<Database>,
        clock: Clock,
        profiles: ProfileSource,
        settings_reloader: SettingsReloader,
        clones: Arc<Clones>,
        upgrader: Arc<Upgrader>,
        make_watcher: F,
    ) -> io::Result<Self>
    where
        W: notify::Watcher + Send + 'static,
        F: FnOnce(Box<dyn FnMut(notify::Result<notify::Event>) + Send>) -> notify::Result<W>,
    {
        let (tx, rx) = mpsc::channel::<MonitorEvent>();
        let watch_tx = tx.clone();
        let handler: Box<dyn FnMut(notify::Result<notify::Event>) + Send> =
            Box::new(move |result| match result {
                Ok(event) if event.need_rescan() => {
                    tracing::warn!(
                        "Project root watcher requested a rescan; scheduling full rescan"
                    );
                    let _ = watch_tx.send(MonitorEvent::RescanRequired);
                }
                Ok(event) => {
                    if !matches!(event.kind, notify::EventKind::Access(_)) {
                        let stale_paths = match event.kind {
                            notify::EventKind::Remove(_)
                            | notify::EventKind::Modify(notify::event::ModifyKind::Name(_)) => {
                                event.paths
                            }
                            _ => Vec::new(),
                        };
                        let _ = watch_tx.send(MonitorEvent::WatchEvent { stale_paths });
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "Project root watcher error; scheduling full rescan");
                    let _ = watch_tx.send(MonitorEvent::RescanRequired);
                }
            });
        let watcher = make_watcher(handler).map_err(io::Error::other)?;

        let settings_tx = tx.clone();
        let last_roots: Mutex<Option<Vec<ProjectRoot>>> = Mutex::new(None);
        profiles.settings.subscribe(move |settings| {
            let roots = &settings.get::<ProjectRoots>().roots;
            let mut last = last_roots.lock().unwrap_or_else(PoisonError::into_inner);
            match last.as_ref() {
                None => *last = Some(roots.clone()),
                Some(previous) if previous == roots => {}
                Some(_) => {
                    *last = Some(roots.clone());
                    let _ = settings_tx.send(MonitorEvent::SettingsChanged);
                }
            }
        });

        let link_profiles = profiles.clone();
        let mut root_state = roots::WatchState::new(
            watcher,
            Arc::clone(&database),
            Arc::clone(&clock),
            profiles,
            settings_reloader,
            clones,
            Arc::clone(&upgrader),
        );
        if let Err(error) = root_state.sync(false, &BTreeSet::new()) {
            tracing::warn!(%error, "cannot scan Project roots at startup");
        }

        let thread = thread::Builder::new()
            .name("steady-projects".to_owned())
            .spawn(move || {
                // What can have changed while no Steady ran.
                let caught_up = refresh_remotes(&database, clock(), &upgrader).and_then(|()| {
                    link_threads(&database, &link_profiles, clock(), Some(&upgrader))
                });
                if let Err(error) = caught_up {
                    tracing::warn!(%error, "cannot catch up with the Projects' repositories");
                }
                run_monitor_loop(rx, &database, &clock, &mut root_state, &upgrader);
            })?;
        Ok(Self {
            stop: Some(tx),
            thread: Some(thread),
        })
    }
}

/// Timers and pending watch invalidations managed by [`run_monitor_loop`].
struct LoopTimers {
    next_reconcile: Instant,
    debounce_until: Option<Instant>,
    debounce_max: Option<Instant>,
    next_unready_retry: Option<Instant>,
    stale_paths: BTreeSet<PathBuf>,
}

impl LoopTimers {
    fn new(has_unready: bool) -> Self {
        let now = Instant::now();
        Self {
            next_reconcile: now + MONITOR_INTERVAL,
            debounce_until: None,
            debounce_max: None,
            next_unready_retry: has_unready.then_some(now + UNREADY_RETRY_INTERVAL),
            stale_paths: BTreeSet::new(),
        }
    }

    fn next_wait(&self) -> Duration {
        let now = Instant::now();
        let deadline = [
            Some(self.next_reconcile),
            self.debounce_until,
            self.next_unready_retry,
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(now + MONITOR_INTERVAL);
        deadline.saturating_duration_since(now)
    }

    fn flush_sync<W: notify::Watcher>(
        &mut self,
        root_state: &mut roots::WatchState<W>,
        database: &Database,
        clock: &Clock,
        rebuild: bool,
        upgrader: &Upgrader,
    ) {
        self.debounce_until = None;
        self.debounce_max = None;
        let stale = std::mem::take(&mut self.stale_paths);
        if let Err(error) = root_state.sync(rebuild, &stale) {
            tracing::warn!(%error, "cannot scan Project roots");
        }
        if let Err(error) = reconcile(database, clock(), upgrader) {
            tracing::warn!(%error, "cannot reconcile Project directories");
        }
        let after = Instant::now();
        self.next_reconcile = after + MONITOR_INTERVAL;
        self.next_unready_retry = root_state
            .has_unready()
            .then_some(after + UNREADY_RETRY_INTERVAL);
    }
}

fn run_monitor_loop<W: notify::Watcher>(
    rx: mpsc::Receiver<MonitorEvent>,
    database: &Database,
    clock: &Clock,
    root_state: &mut roots::WatchState<W>,
    upgrader: &Upgrader,
) {
    let mut timers = LoopTimers::new(root_state.has_unready());

    loop {
        match rx.recv_timeout(timers.next_wait()) {
            Ok(MonitorEvent::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            Ok(first) => {
                let mut immediate_sync = false;
                let mut clear_watch_suppressions = false;
                let mut rebuild_watches = false;
                let mut saw_watch_event = false;
                let mut classify = |event: MonitorEvent| {
                    match event {
                        MonitorEvent::Stop => return true,
                        MonitorEvent::SettingsChanged => {
                            immediate_sync = true;
                            clear_watch_suppressions = true;
                        }
                        MonitorEvent::RescanRequired => {
                            immediate_sync = true;
                            rebuild_watches = true;
                        }
                        MonitorEvent::WatchEvent { stale_paths } => {
                            saw_watch_event = true;
                            timers.stale_paths.extend(stale_paths);
                        }
                    }
                    false
                };
                if classify(first) {
                    return;
                }
                for _ in 0..MAX_DRAIN_BATCH {
                    let Ok(extra) = rx.try_recv() else {
                        break;
                    };
                    if classify(extra) {
                        return;
                    }
                }
                if immediate_sync {
                    if clear_watch_suppressions {
                        root_state.clear_watch_limit_saturation();
                        root_state.clear_failed_watches();
                    }
                    timers.flush_sync(root_state, database, clock, rebuild_watches, upgrader);
                } else if saw_watch_event {
                    let event_at = Instant::now();
                    let max_at = *timers
                        .debounce_max
                        .get_or_insert(event_at + MAX_WATCH_DEBOUNCE);
                    if event_at >= max_at {
                        timers.flush_sync(root_state, database, clock, false, upgrader);
                    } else {
                        timers.debounce_until = Some((event_at + WATCH_DEBOUNCE).min(max_at));
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                if timers.debounce_until.is_some_and(|at| now >= at) {
                    timers.flush_sync(root_state, database, clock, false, upgrader);
                } else if timers.next_unready_retry.is_some_and(|at| now >= at) {
                    if let Err(error) = root_state.retry_unready() {
                        tracing::warn!(%error, "cannot retry Project root candidates");
                    }
                    timers.next_unready_retry = root_state
                        .has_unready()
                        .then_some(Instant::now() + UNREADY_RETRY_INTERVAL);
                } else if now >= timers.next_reconcile {
                    if root_state.has_unwatched_existing_root() {
                        root_state.clear_watch_limit_saturation();
                        timers.flush_sync(root_state, database, clock, false, upgrader);
                    } else {
                        if let Err(error) = reconcile(database, clock(), upgrader) {
                            tracing::warn!(%error, "cannot reconcile Project directories");
                        }
                        timers.next_reconcile = Instant::now() + MONITOR_INTERVAL;
                    }
                }
            }
        }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(MonitorEvent::Stop);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn resolve(
    database: &Database,
    cwd: &str,
    now: Timestamp,
    upgrader: &Upgrader,
) -> rusqlite::Result<Outcome> {
    let path = Path::new(cwd);
    if !path.is_absolute() || !path.is_dir() {
        return Ok(refuse(
            ErrorCode::InvalidCwd,
            "the cwd isn't an absolute path to a directory",
        ));
    }
    let Ok(repo_path) = git::resolve_repo_with_upgrader(path, Some(upgrader)) else {
        return Ok(Outcome::Result(ResponseBody::ProjectResolved {
            project: None,
        }));
    };
    let project = database.read(|connection| db_projects::by_path(connection, &repo_path))?;
    let project = match project {
        Some(project) if project.missing => {
            let remote = git::remote_url_with_upgrader(Path::new(&repo_path), Some(upgrader));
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

fn trust(
    database: &Database,
    profiles: &Profiles,
    project_id: &ProjectId,
) -> rusqlite::Result<Outcome> {
    let found = database.read(|connection| {
        let Some(project) = db_projects::get(connection, project_id)? else {
            return Ok(None);
        };
        let stored = db_projects::pi_trust(connection, project_id)?;
        Ok(Some((project, stored)))
    })?;
    Ok(match found {
        Some((project, stored)) => {
            let trust = crate::project_trust::status_from_stored(profiles, &project, stored);
            Outcome::Result(ResponseBody::ProjectTrust { trust })
        }
        None => unknown_project(),
    })
}

fn set_trust(
    ctx: &ProjectContext,
    key: DedupeKey,
    project_id: ProjectId,
    decision: Option<ProjectTrustDecision>,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let current_profiles = ctx.profiles.current();
    let pre_project = ctx
        .database
        .read(|connection| db_projects::get(connection, &project_id))?;
    let pre_pi_trust = pre_project.as_ref().map(|project| {
        (
            project.path.clone(),
            crate::project_trust::pi_trust_from_profiles(
                &current_profiles,
                Path::new(&project.path),
            ),
        )
    });
    ctx.database.write(move |tx| {
        dedupe::once(tx, &key, now, |tx| {
            let Some(project) = db_projects::get(tx, &project_id)? else {
                return Ok(unknown_project());
            };
            db_projects::set_pi_trust(tx, &project_id, decision)?;
            let pi_trust_file = match &pre_pi_trust {
                Some((path, value)) if *path == project.path => *value,
                _ => crate::project_trust::pi_trust_from_profiles(
                    &current_profiles,
                    Path::new(&project.path),
                ),
            };
            let trust =
                crate::project_trust::build_status(project.id.clone(), decision, pi_trust_file);
            if let Some(effective) = trust.decision {
                crate::project_trust::resolve_open_for_project(
                    tx,
                    &project_id,
                    effective,
                    ResolvedBy::from_principal(key.principal),
                    &current_profiles,
                    now,
                )?;
            }
            Ok(Outcome::Result(ResponseBody::ProjectTrustSet { trust }))
        })
    })
}

struct PreparedRepo {
    path: String,
    remote_url: Option<String>,
}

/// Reads the repository that `path` is in. `upgrader` is `None` when the caller already holds off
/// an upgrade, which it must not do twice.
fn prepare_existing_repo(
    path: &str,
    upgrader: Option<&Upgrader>,
) -> Result<PreparedRepo, RequestError> {
    let dir = Path::new(path);
    if !dir.is_absolute() || !dir.is_dir() {
        return Err(RequestError {
            code: ErrorCode::InvalidProjectPath,
            message: "the path isn't an absolute path to an existing directory".to_owned(),
            details: None,
        });
    }
    let repo_path = git::resolve_repo_with_upgrader(dir, upgrader).map_err(resolve_error)?;
    let remote_url = git::remote_url_with_upgrader(Path::new(&repo_path), upgrader);
    Ok(PreparedRepo {
        path: repo_path,
        remote_url,
    })
}

/// The repository path that `dir` is in, if it is an existing directory inside a git repository.
pub(crate) fn repo_path(dir: &str) -> Option<String> {
    prepare_existing_repo(dir, None)
        .ok()
        .map(|prepared| prepared.path)
}

/// The Project of the repository that `dir` is in, which Migration adds if there is none, with
/// `title`. The inner value is `None` for a directory in no repository, and the bool reports
/// whether this call created the Project. The caller holds off an upgrade.
pub(crate) fn ensure(
    ctx: &ProjectContext,
    dir: &str,
    title: Option<String>,
    now: Timestamp,
) -> rusqlite::Result<Option<(Project, bool)>> {
    let Ok(prepared) = prepare_existing_repo(dir, None) else {
        return Ok(None);
    };
    let (project, is_new) = ctx.database.write(move |tx| {
        if let Some(project) = db_projects::by_path(tx, &prepared.path)? {
            return Ok((Some(project), false));
        }
        match insert_project(tx, prepared, title, now)? {
            Ok(project) => Ok((Some(project), true)),
            Err(_) => Ok((None, false)),
        }
    })?;
    if is_new {
        refresh_live_settings(ctx);
        link_threads(&ctx.database, &ctx.profiles, now, None)?;
    }
    Ok(project.map(|project| (project, is_new)))
}

/// The one missing Project that holds the migrated Threads whose directory is gone, along with
/// whether this call created it.
pub(crate) fn ensure_missing(
    ctx: &ProjectContext,
    now: Timestamp,
) -> rusqlite::Result<(Project, bool)> {
    ctx.database.write(move |tx| {
        if let Some(project) = db_projects::by_path(tx, MISSING_PROJECT_PATH)? {
            return Ok((project, false));
        }
        let project = Project {
            id: ProjectId::new(fresh_id(now)?.to_string()),
            path: MISSING_PROJECT_PATH.to_owned(),
            title: Some(MISSING_PROJECT_TITLE.to_owned()),
            found_by_root: false,
            missing: true,
            remote_url: None,
        };
        db_projects::create(tx, &project, now)?;
        Ok((project, true))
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

/// Links every Thread that is in no Project to the one its directory is in, if there is one,
/// and republishes each linked Thread's Environment index record. A Thread that is created from
/// now on finds its Project itself. `upgrader` is `None` when the caller already holds off an
/// upgrade, which it must not do twice.
pub(crate) fn link_threads(
    database: &Database,
    profiles: &ProfileSource,
    now: Timestamp,
    upgrader: Option<&Upgrader>,
) -> rusqlite::Result<()> {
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
            let repo = dir
                .is_dir()
                .then(|| git::resolve_repo_with_upgrader(dir, upgrader).ok())
                .flatten();
            repo.filter(|repo| paths.contains(repo))
        });
        if let Some(repo) = repo {
            inside.push((thread_id, repo.clone()));
        }
    }
    if inside.is_empty() {
        return Ok(());
    }
    let current_profiles = profiles.current();
    database.write(move |tx| {
        for (thread_id, repo) in &inside {
            if db_threads::link_to_project_at(tx, thread_id, repo, now)? {
                crate::threads::index::publish(tx, thread_id, &current_profiles, now)?;
            }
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
    let prepared = check_optional_title(title.as_deref())
        .and_then(|()| prepare_existing_repo(&path, Some(&ctx.upgrader)));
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
        link_threads(&ctx.database, &ctx.profiles, now, Some(&ctx.upgrader))?;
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
    // Held across `git::clone`, `prepare_existing_repo`, and the database write so Project-root
    // discovery cannot register the newly cloned repository before `clone_project` does.
    let mut _clone_target = None;
    let cloned = check_optional_title(title.as_deref())
        .and_then(|()| clone_target(&ctx.profiles, &source, destination.as_deref()))
        .and_then(|(url, target)| {
            let canonical_target = check_vacant(&target, &known)?;
            _clone_target = Some(ctx.clones.reserve_target(canonical_target));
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
            prepare_existing_repo(&target.to_string_lossy(), None)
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
/// has its repository there, even if that is missing now. It makes the directory `target` goes in
/// and returns the canonical path `target` will occupy.
fn check_vacant(target: &Path, known: &BTreeSet<String>) -> Result<PathBuf, RequestError> {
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
    Ok(path)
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

    let prepared = match prepare_existing_repo(&path, None) {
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
        for _ in 0..SETTINGS_CAS_ATTEMPTS {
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
        link_threads(&ctx.database, &ctx.profiles, now, None)?;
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
    let current_profiles = ctx.profiles.current();
    remove_or_delete(
        ctx,
        key,
        project_id,
        now,
        |connection, project_id| {
            let Some(project) = db_projects::get(connection, project_id)? else {
                return Ok(Err(unknown_project()));
            };
            let thread_count = db_threads::count_by_project(connection, project_id)?;
            if thread_count > 0 && !force {
                return Ok(Err(project_has_threads(thread_count)));
            }
            Ok(Ok(project))
        },
        move |tx, project_id| {
            if db_projects::get(tx, &project_id)?.is_none() {
                return Ok(unknown_project());
            }
            let thread_count = db_threads::count_by_project(tx, &project_id)?;
            if thread_count > 0 && !force {
                return Ok(project_has_threads(thread_count));
            }
            db_projects::remove(tx, &project_id, &current_profiles, now)?;
            Ok(Outcome::Result(ResponseBody::ProjectRemoved))
        },
    )
}

fn delete(
    ctx: &ProjectContext,
    key: DedupeKey,
    project_id: ProjectId,
    confirm: bool,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    remove_or_delete(
        ctx,
        key,
        project_id,
        now,
        |connection, project_id| {
            if !confirm {
                return Ok(Err(Outcome::Error(RequestError {
                    code: ErrorCode::ConfirmationRequired,
                    message:
                        "deleting a Project permanently deletes its Threads; set `confirm` to true"
                            .to_owned(),
                    details: None,
                })));
            }
            match db_projects::get(connection, project_id)? {
                Some(project) => Ok(Ok(project)),
                None => Ok(Err(unknown_project())),
            }
        },
        move |tx, project_id| match db_projects::delete_with_threads(tx, &project_id, now)? {
            Some(deleted_threads) => Ok(Outcome::Result(ResponseBody::ProjectDeleted {
                deleted_threads,
            })),
            None => Ok(unknown_project()),
        },
    )
}

/// Shared CAS root-exclusion, database mutation, rollback, and live-settings refresh flow for
/// `project_remove` and `project_delete`.
fn remove_or_delete(
    ctx: &ProjectContext,
    key: DedupeKey,
    project_id: ProjectId,
    now: Timestamp,
    preflight: impl FnOnce(
        &rusqlite::Connection,
        &ProjectId,
    ) -> rusqlite::Result<Result<Project, Outcome>>,
    apply: impl FnOnce(&mut WriteTx<'_>, ProjectId) -> rusqlite::Result<Outcome> + Send + 'static,
) -> rusqlite::Result<Outcome> {
    let _holding_off = ctx.upgrader.hold_off();
    let files = ctx.settings.change();
    if let Some(recorded) = ctx
        .database
        .write(move |tx| dedupe::current(tx, &key, now))?
    {
        return Ok(recorded);
    }

    let project = match ctx
        .database
        .read(|connection| preflight(connection, &project_id))?
    {
        Ok(project) => project,
        Err(refusal) => return record_outcome(&ctx.database, key, now, refusal),
    };

    let rewrote_settings = if project.found_by_root {
        match exclude_project_from_roots(ctx, &files, &project.path) {
            Ok(rewrote) => rewrote,
            Err(error) if error.code == ErrorCode::SettingsConflict => {
                // Do not permanently poison dedupe on a transient external settings write conflict.
                return Ok(Outcome::Error(error));
            }
            Err(error) => return record_outcome(&ctx.database, key, now, Outcome::Error(error)),
        }
    } else {
        None
    };

    if rewrote_settings.is_some() {
        // Apply the new exclude in LiveSettings before deleting from the database so a concurrent
        // root scan cannot race and rediscover the Project.
        ctx.profiles.settings.catch_up_locked(&files);
    }

    let result = ctx
        .database
        .write(move |tx| dedupe::once(tx, &key, now, move |tx| apply(tx, project_id)));

    if !matches!(result, Ok(Outcome::Result(_))) {
        rollback_settings_exclude(ctx, &files, rewrote_settings);
    }
    drop(files);
    let outcome = result?;

    if matches!(outcome, Outcome::Result(_)) {
        refresh_live_settings(ctx);
    }
    Ok(outcome)
}

/// Appends a root-found Project's relative path to every matching `[[projects.roots]]` entry in
/// `steady.toml` via CAS, retrying transient conflicts. Returns the new revision and the prior
/// text (for rollback if the database write fails), or `None` when no edit was needed.
fn exclude_project_from_roots(
    ctx: &ProjectContext,
    files: &Changing<'_>,
    project_path: &str,
) -> Result<Option<(SettingsRevision, String)>, RequestError> {
    let mut last_error = None;
    for _ in 0..SETTINGS_CAS_ATTEMPTS {
        let (base, text) = ctx.settings.text()?;
        if text.is_empty() {
            return Ok(None);
        }
        let exclusions = roots::exclusions_for_text(&text, project_path, &ctx.profiles.variables)?;
        if exclusions.is_empty() {
            return Ok(None);
        }
        match files.exclude_in_roots(&base, &exclusions) {
            Ok(Some(revision)) => return Ok(Some((revision, text))),
            Ok(None) => return Ok(None),
            Err(error) if error.code == ErrorCode::SettingsConflict => {
                last_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.expect("at least one CAS attempt ran"))
}

fn rollback_settings_exclude(
    ctx: &ProjectContext,
    files: &Changing<'_>,
    rewrote: Option<(SettingsRevision, String)>,
) {
    if let Some((revision, old_text)) = rewrote {
        if let Err(error) = files.replace(&revision, old_text) {
            tracing::error!(
                message = error.message,
                "cannot put `steady.toml` back after removing a Project failed"
            );
        } else {
            ctx.profiles.settings.catch_up_locked(files);
        }
    }
}

fn project_has_threads(thread_count: u64) -> Outcome {
    refuse(
        ErrorCode::ProjectHasThreads,
        &format!(
            "the Project still has {thread_count} Thread(s); pass `force: true` to \
             remove it anyway or use `project_delete` to delete them"
        ),
    )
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
    RequestError::new(code, message)
}

fn resolve_error(error: git::ResolveError) -> RequestError {
    let code = match error {
        git::ResolveError::NotAGitRepository => ErrorCode::NotAGitRepository,
        git::ResolveError::Io(_) | git::ResolveError::NonUtf8Path(_) => {
            ErrorCode::InvalidProjectPath
        }
    };
    RequestError::new(code, error.to_string())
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

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::sync::atomic::AtomicUsize;

    use stead_protocol::Ulid;
    use stead_protocol::UuidV7;
    use stead_protocol::server::Principal;
    use stead_protocol::thread::{AccessLevel, Thread, ThreadState};
    use stead_protocol::thread_log::ThreadId;

    use super::*;
    use crate::lock::InstanceLock;
    use crate::settings::watch::Watcher as SettingsWatcher;

    fn now() -> Timestamp {
        Timestamp::from_unix_millis(1_700_000_000_000).unwrap()
    }

    /// A database, a repository with an `origin`, and the `steady.toml` that names its directory
    /// as a Project root.
    struct World {
        dir: PathBuf,
        repo: String,
        database: Arc<Database>,
        settings: Arc<SettingsFiles>,
        profiles: ProfileSource,
        watcher: SettingsWatcher,
        upgrader: Arc<Upgrader>,
    }

    impl World {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "sr-upgrade-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("root/repo")).unwrap();
            let dir = fs::canonicalize(&dir).unwrap();
            let repo = dir.join("root/repo");
            for args in [
                &["init"][..],
                &["remote", "add", "origin", "git@github.com:soodoh/stead.git"],
            ] {
                let status = Command::new("git")
                    .arg("-C")
                    .arg(&repo)
                    .args(args)
                    .status()
                    .unwrap();
                assert!(status.success(), "git {args:?}");
            }
            fs::write(
                dir.join("steady.toml"),
                format!("[[projects.roots]]\npath = {:?}\n", dir.join("root")),
            )
            .unwrap();
            let settings = Arc::new(SettingsFiles::new(
                dir.join("steady.toml"),
                dir.join("secrets.toml"),
                crate::settings::registry(),
            ));
            let watcher = SettingsWatcher::start(Arc::clone(&settings), |_| ()).unwrap();
            let profiles = ProfileSource {
                settings: watcher.settings().clone(),
                files: Arc::clone(&settings),
                variables: Arc::new(|_| None),
            };
            let database = Database::open(
                &dir.join("db.sqlite"),
                &dir.join("progress"),
                crate::database::MIGRATIONS,
                now(),
                |_| (),
            )
            .unwrap();
            let lock = InstanceLock::acquire(&dir.join("lock")).unwrap();
            Self {
                repo: repo.to_str().unwrap().to_owned(),
                dir,
                database: Arc::new(database),
                settings,
                profiles,
                watcher,
                upgrader: Arc::new(Upgrader::new(lock)),
            }
        }

        /// Adds the repository as a Project that was last seen `missing` or not, without a remote
        /// URL.
        fn add_project(&self, missing: bool) {
            let project = Project {
                id: ProjectId::new("01HF7YAT00PROJECT000000001"),
                path: self.repo.clone(),
                title: None,
                found_by_root: false,
                missing,
                remote_url: None,
            };
            self.database
                .write(move |tx| db_projects::create(tx, &project, now()))
                .unwrap();
        }

        fn project(&self) -> Option<Project> {
            self.database
                .read(|connection| db_projects::by_path(connection, &self.repo))
                .unwrap()
        }
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn project_resolve_starts_no_git_during_an_upgrade() {
        let world = World::new();
        world.add_project(false);
        let body = RequestBody::ProjectResolve {
            cwd: world.repo.clone(),
        };
        let profiles = world.profiles.current();
        let outcome = world.upgrader.assert_waits_for_an_upgrade(|| {
            answer(&world.database, &profiles, body, now(), &world.upgrader)
        });
        assert_eq!(
            outcome.unwrap(),
            Outcome::Result(ResponseBody::ProjectResolved {
                project: world.project()
            })
        );
    }

    #[test]
    fn a_returned_projects_remote_is_not_read_during_an_upgrade() {
        let world = World::new();
        world.add_project(true);
        world
            .upgrader
            .assert_waits_for_an_upgrade(|| reconcile(&world.database, now(), &world.upgrader))
            .unwrap();
        let project = world.project().unwrap();
        assert_eq!(
            project.remote_url.as_deref(),
            Some("github.com/soodoh/stead")
        );
    }

    #[test]
    fn remotes_are_not_refreshed_during_an_upgrade() {
        let world = World::new();
        world.add_project(false);
        world
            .upgrader
            .assert_waits_for_an_upgrade(|| {
                refresh_remotes(&world.database, now(), &world.upgrader)
            })
            .unwrap();
        let project = world.project().unwrap();
        assert_eq!(
            project.remote_url.as_deref(),
            Some("github.com/soodoh/stead")
        );
    }

    #[test]
    fn project_add_starts_no_git_during_an_upgrade() {
        let world = World::new();
        let ctx = ProjectContext {
            database: Arc::clone(&world.database),
            settings: Arc::clone(&world.settings),
            profiles: world.profiles.clone(),
            settings_reloader: world.watcher.reloader(),
            clones: Arc::default(),
            upgrader: Arc::clone(&world.upgrader),
        };
        let key = DedupeKey {
            principal: Principal::Local,
            client_request_id: UuidV7::from_u128(0x7000_8000_0000_0000_0000).unwrap(),
        };
        let body = RequestBody::ProjectAdd {
            path: world.repo.clone(),
            title: None,
        };
        let outcome = world
            .upgrader
            .assert_waits_for_an_upgrade(|| handle(&ctx, key, body, now()));
        assert!(matches!(
            outcome.unwrap(),
            Outcome::Result(ResponseBody::ProjectAdded { .. })
        ));
    }

    #[test]
    fn threads_are_not_linked_during_an_upgrade() {
        let world = World::new();
        world.add_project(false);
        let thread = Thread {
            id: ThreadId::new(Ulid::from_u128(1).to_string()),
            project_id: None,
            cwd: world.repo.clone(),
            title: None,
            state: ThreadState::Idle,
            profile: "claude".to_owned(),
            model: None,
            effort: None,
            model_options: BTreeMap::new(),
            access_level: AccessLevel::FullAccess,
            plan_mode: false,
            parent: None,
        };
        world
            .database
            .write(move |tx| db_threads::create(tx, &thread, now()))
            .unwrap();
        world
            .upgrader
            .assert_waits_for_an_upgrade(|| {
                let upgrader = Some(&*world.upgrader);
                link_threads(&world.database, &world.profiles, now(), upgrader)
            })
            .unwrap();
        let unlinked = world.database.read(db_threads::unlinked).unwrap();
        assert_eq!(unlinked, []);
    }

    #[test]
    fn project_roots_are_not_read_during_an_upgrade() {
        let world = World::new();
        let _monitor = world.upgrader.assert_waits_for_an_upgrade(|| {
            Monitor::start(
                Arc::clone(&world.database),
                Arc::new(now),
                world.profiles.clone(),
                world.watcher.reloader(),
                Arc::default(),
                Arc::clone(&world.upgrader),
            )
            .unwrap()
        });
        let project = world.project().unwrap();
        assert_eq!(
            project.remote_url.as_deref(),
            Some("github.com/soodoh/stead")
        );
    }
}
