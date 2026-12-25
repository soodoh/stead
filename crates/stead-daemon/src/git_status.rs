//! Background git status publishing and fetch-while-viewed scheduling.
//!
//! Computes live `git_status` Environment index records (branch, dirty count, ahead/behind, and a
//! preserved pull request badge slot) for every Project and Thread workspace, and runs `git fetch`
//! every `git.fetch_interval` (default 60 s) strictly for repositories with an active View in
//! [`ViewActivityTracker`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use stead_protocol::Timestamp;
use stead_protocol::environment_index::IndexRecord;
use stead_protocol::git_status::{GIT_STATUS_RECORD_KIND, GitStatusRecord, PullRequestBadge};
use stead_protocol::project::ProjectId;
use stead_protocol::thread_log::ThreadId;

use crate::connections::Clock;
use crate::database::{
    Database, WriteTx, environment_index, projects as db_projects, threads as db_threads,
};
use crate::profile::ProfileSource;
use crate::projects::git::{self, RepoStatus, ResolveError};
use crate::settings::sections::Git;
use crate::view_activity::ViewActivityTracker;

/// How often local `git status` refreshes while at least one Project or Thread is viewed.
const VIEWED_STATUS_INTERVAL: Duration = Duration::from_secs(1);

/// How often local `git status` refreshes when no target is viewed.
const UNVIEWED_STATUS_INTERVAL: Duration = Duration::from_secs(5);

/// Events that wake the [`Monitor`] thread.
enum Event {
    /// A Project or Thread was created, moved, or changed missing/present state.
    TargetsChanged,
    /// A Project or Thread gained its first viewer or lost its last.
    ViewsChanged,
    /// `git.fetch_interval` changed in `steady.toml`.
    SettingsChanged,
    /// A background `git fetch` completed (successfully or not) for this repository key.
    FetchFinished(PathBuf),
    /// Stop both background threads.
    Stop,
}

/// Non-blocking handle that tells the [`Monitor`] when Projects or Threads change.
#[derive(Clone)]
pub struct Notifier(Sender<Event>);

impl Notifier {
    /// Wakes the monitor to refresh git status targets. Never blocks.
    pub fn targets_changed(&self) {
        let _ = self.0.send(Event::TargetsChanged);
    }
}

/// Receiving end paired with [`Notifier`], taken by [`Monitor::start`].
pub struct Notifications(mpsc::Receiver<Event>);

/// Creates a [`Notifier`] / [`Notifications`] pair for waking the git status monitor.
pub fn notifier() -> (Notifier, Notifications) {
    let (tx, rx) = mpsc::channel();
    (Notifier(tx), Notifications(rx))
}

/// Sets or clears the pull request badge on the `git_status` Environment index record for `key`
/// (a Project's or Thread's id) without disturbing its branch, dirty count, or ahead/behind.
///
/// Intended for the forge integration (#198).
pub fn set_pull_request(
    tx: &mut WriteTx<'_>,
    key: &str,
    pull_request: Option<PullRequestBadge>,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let existing = read_existing(tx, key)?;
    if existing.is_none() && pull_request.is_none() {
        return Ok(());
    }
    let mut record = existing.unwrap_or_default();
    record.pull_request = pull_request;
    write_record(tx, key, &record, now)
}

/// Background worker that publishes `git_status` Environment index records and runs `git fetch`
/// strictly for currently viewed Projects and Threads.
pub struct Monitor {
    stop: Option<Sender<Event>>,
    stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    /// Starts the git status monitor thread and its dedicated fetch worker thread.
    pub fn start(
        database: Arc<Database>,
        clock: Clock,
        profiles: ProfileSource,
        view_activity: Arc<ViewActivityTracker>,
        notifier: &Notifier,
        notifications: Notifications,
    ) -> std::io::Result<Self> {
        let tx = notifier.0.clone();
        let rx = notifications.0;

        let views_tx = tx.clone();
        view_activity.on_change(move || {
            let _ = views_tx.send(Event::ViewsChanged);
        });

        let settings_tx = tx.clone();
        let last_interval: Mutex<Option<Duration>> = Mutex::new(None);
        profiles.settings.subscribe(move |settings| {
            let interval = settings.get::<Git>().fetch_interval.0;
            let mut last = last_interval.lock().unwrap_or_else(PoisonError::into_inner);
            match *last {
                None => *last = Some(interval),
                Some(prev) if prev == interval => {}
                Some(_) => {
                    *last = Some(interval);
                    let _ = settings_tx.send(Event::SettingsChanged);
                }
            }
        });

        let stopping = Arc::new(AtomicBool::new(false));
        let worker_stopping = Arc::clone(&stopping);
        let worker_home = (profiles.variables)("HOME");
        let fetch_done_tx = tx.clone();
        let (fetch_tx, fetch_rx) = mpsc::channel::<FetchJob>();
        let fetch_thread = thread::Builder::new()
            .name("steady-git-fetch".to_owned())
            .spawn(move || {
                while let Ok(job) = fetch_rx.recv() {
                    if worker_stopping.load(Ordering::SeqCst) {
                        break;
                    }
                    let is_stopping = || worker_stopping.load(Ordering::SeqCst);
                    if let Err(error) = git::fetch(&job.dir, worker_home.as_deref(), &is_stopping)
                        && !is_stopping()
                    {
                        tracing::debug!(
                            dir = %job.dir.display(),
                            %error,
                            "background git fetch failed"
                        );
                    }
                    if fetch_done_tx
                        .send(Event::FetchFinished(job.repo_key))
                        .is_err()
                    {
                        break;
                    }
                }
            })?;

        let loop_stopping = Arc::clone(&stopping);
        let thread = thread::Builder::new()
            .name("steady-git-status".to_owned())
            .spawn(move || {
                let mut state = MonitorState {
                    database,
                    clock,
                    profiles,
                    view_activity,
                    fetch_tx: Some(fetch_tx),
                    last_fetch_attempt: BTreeMap::new(),
                    in_flight: BTreeSet::new(),
                    repo_keys_by_dir: BTreeMap::new(),
                };
                state.run(rx, &loop_stopping);
                drop(state.fetch_tx.take());
                let _ = fetch_thread.join();
            })?;

        Ok(Self {
            stop: Some(tx),
            stopping,
            thread: Some(thread),
        })
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(Event::Stop);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct FetchJob {
    repo_key: PathBuf,
    dir: PathBuf,
}

#[derive(Clone)]
enum TargetKey {
    Project(ProjectId),
    Thread(ThreadId),
}

impl TargetKey {
    fn as_str(&self) -> &str {
        match self {
            Self::Project(id) => id.as_str(),
            Self::Thread(id) => id.as_str(),
        }
    }
}

struct Target {
    key: TargetKey,
    dir: PathBuf,
    missing: bool,
}

struct MonitorState {
    database: Arc<Database>,
    clock: Clock,
    profiles: ProfileSource,
    view_activity: Arc<ViewActivityTracker>,
    fetch_tx: Option<Sender<FetchJob>>,
    /// When the last fetch attempt was dispatched per resolved repository key.
    last_fetch_attempt: BTreeMap<PathBuf, Instant>,
    /// Repositories with a fetch currently queued or running on the fetch worker.
    in_flight: BTreeSet<PathBuf>,
    /// Cached canonical common repo root per working directory, used to refresh all targets
    /// sharing a repository after a fetch finishes.
    repo_keys_by_dir: BTreeMap<PathBuf, PathBuf>,
}

impl MonitorState {
    fn run(&mut self, rx: mpsc::Receiver<Event>, stopping: &AtomicBool) {
        let mut targets = self.load_targets();
        self.refresh_statuses(&targets, None);
        let mut next_fetch = self.dispatch_due_fetches(&targets);
        let mut next_status = Instant::now() + self.status_interval();

        loop {
            if stopping.load(Ordering::SeqCst) {
                return;
            }
            let now = Instant::now();
            let deadline = next_fetch.map_or(next_status, |fetch_at| fetch_at.min(next_status));
            let wait = deadline.saturating_duration_since(now);
            match rx.recv_timeout(wait) {
                Ok(first) => {
                    let mut refresh_all = false;
                    let mut check_fetches = false;
                    let mut finished_repos = BTreeSet::new();
                    let mut classify = |event| {
                        match event {
                            Event::Stop => return true,
                            Event::TargetsChanged => {
                                refresh_all = true;
                                check_fetches = true;
                            }
                            Event::ViewsChanged => {
                                refresh_all = true;
                                check_fetches = true;
                            }
                            Event::SettingsChanged => {
                                check_fetches = true;
                            }
                            Event::FetchFinished(repo_key) => {
                                finished_repos.insert(repo_key);
                            }
                        }
                        false
                    };
                    if classify(first) {
                        return;
                    }
                    while let Ok(extra) = rx.try_recv() {
                        if classify(extra) {
                            return;
                        }
                    }
                    for repo_key in &finished_repos {
                        self.in_flight.remove(repo_key);
                    }
                    if refresh_all {
                        targets = self.load_targets();
                        self.refresh_statuses(&targets, None);
                        next_status = Instant::now() + self.status_interval();
                    } else if !finished_repos.is_empty() {
                        self.refresh_statuses(&targets, Some(&finished_repos));
                    }
                    if check_fetches || !finished_repos.is_empty() {
                        next_fetch = self.dispatch_due_fetches(&targets);
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {
                    let now = Instant::now();
                    if now >= next_status {
                        targets = self.load_targets();
                        self.refresh_statuses(&targets, None);
                        next_status = Instant::now() + self.status_interval();
                    }
                    next_fetch = self.dispatch_due_fetches(&targets);
                }
            }
        }
    }

    fn status_interval(&self) -> Duration {
        let (projects, threads) = self.view_activity.viewed_targets();
        if projects.is_empty() && threads.is_empty() {
            UNVIEWED_STATUS_INTERVAL
        } else {
            VIEWED_STATUS_INTERVAL
        }
    }

    fn load_targets(&self) -> Vec<Target> {
        let loaded = self.database.read(|connection| {
            let projects = db_projects::all(connection)?;
            let threads = db_threads::all(connection)?;
            Ok((projects, threads))
        });
        let Ok((projects, threads)) = loaded else {
            return Vec::new();
        };
        let mut targets = Vec::with_capacity(projects.len() + threads.len());
        for project in projects {
            targets.push(Target {
                key: TargetKey::Project(project.id),
                dir: PathBuf::from(project.path),
                missing: project.missing,
            });
        }
        for thread in threads {
            targets.push(Target {
                key: TargetKey::Thread(thread.id),
                dir: PathBuf::from(thread.cwd),
                missing: false,
            });
        }
        targets
    }

    fn refresh_statuses(&mut self, targets: &[Target], only_repos: Option<&BTreeSet<PathBuf>>) {
        let live_dirs: BTreeSet<&Path> =
            targets.iter().map(|target| target.dir.as_path()).collect();
        self.repo_keys_by_dir
            .retain(|dir, _| live_dirs.contains(dir.as_path()));

        let mut status_cache: BTreeMap<&Path, StatusOutcome> = BTreeMap::new();
        let mut updates = Vec::new();

        for target in targets {
            if let Some(repos) = only_repos {
                let matches = self
                    .repo_keys_by_dir
                    .get(&target.dir)
                    .is_some_and(|key| repos.contains(key));
                if !matches {
                    continue;
                }
            }

            let outcome = if target.missing || !target.dir.is_dir() {
                StatusOutcome::Unavailable
            } else {
                status_cache
                    .entry(target.dir.as_path())
                    .or_insert_with(|| inspect_dir(&target.dir))
                    .clone()
            };

            let status = match outcome {
                StatusOutcome::Available(status) => Some(status),
                StatusOutcome::Unavailable => None,
                StatusOutcome::TransientError => continue,
            };
            updates.push((target.key.clone(), status));
        }

        if updates.is_empty() {
            return;
        }
        let now = (self.clock)();
        if let Err(error) = self.database.write(move |tx| {
            for (key, status) in updates {
                let exists = match &key {
                    TargetKey::Project(id) => db_projects::get(tx, id)?.is_some(),
                    TargetKey::Thread(id) => db_threads::get(tx, id)?.is_some(),
                };
                if !exists {
                    continue;
                }
                apply_status(tx, key.as_str(), status, now)?;
            }
            Ok(())
        }) {
            tracing::warn!(%error, "cannot publish git_status records");
        }
    }

    /// Dispatches due `git fetch` jobs strictly for repositories currently viewed via
    /// `view_activity`, and returns the earliest future instant when another fetch becomes due.
    fn dispatch_due_fetches(&mut self, targets: &[Target]) -> Option<Instant> {
        let interval = self
            .profiles
            .settings
            .current()
            .get::<Git>()
            .fetch_interval
            .0;
        let now = Instant::now();
        // Keep cooldown entries until their interval elapses so closing and immediately reopening
        // a View cannot bypass `git.fetch_interval`.
        self.last_fetch_attempt
            .retain(|_, last| now.duration_since(*last) < interval);

        let (viewed_projects, viewed_threads) = self.view_activity.viewed_targets();
        if viewed_projects.is_empty() && viewed_threads.is_empty() {
            return None;
        }

        let mut viewed_repos: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
        for target in targets {
            let is_viewed = match &target.key {
                TargetKey::Project(id) => viewed_projects.contains(id),
                TargetKey::Thread(id) => viewed_threads.contains(id),
            };
            if !is_viewed || target.missing || !target.dir.is_dir() {
                continue;
            }
            let repo_key = self.resolve_repo_key(&target.dir);
            viewed_repos
                .entry(repo_key)
                .or_insert_with(|| target.dir.clone());
        }

        let mut next_due: Option<Instant> = None;
        for (repo_key, dir) in viewed_repos {
            if self.in_flight.contains(&repo_key) {
                continue;
            }
            if let Some(&last) = self.last_fetch_attempt.get(&repo_key) {
                let due_at = last + interval;
                if now < due_at {
                    next_due = Some(next_due.map_or(due_at, |earliest| earliest.min(due_at)));
                    continue;
                }
            }
            if let Some(fetch_tx) = &self.fetch_tx
                && fetch_tx
                    .send(FetchJob {
                        repo_key: repo_key.clone(),
                        dir,
                    })
                    .is_ok()
            {
                self.in_flight.insert(repo_key.clone());
                self.last_fetch_attempt.insert(repo_key, now);
                let due_at = now + interval;
                next_due = Some(next_due.map_or(due_at, |earliest| earliest.min(due_at)));
            }
        }
        next_due
    }

    fn resolve_repo_key(&mut self, dir: &Path) -> PathBuf {
        if let Some(cached) = self.repo_keys_by_dir.get(dir) {
            return cached.clone();
        }
        let key = git::resolve_repo(dir)
            .map(PathBuf::from)
            .ok()
            .or_else(|| std::fs::canonicalize(dir).ok())
            .unwrap_or_else(|| dir.to_path_buf());
        self.repo_keys_by_dir.insert(dir.to_path_buf(), key.clone());
        key
    }
}

#[derive(Clone)]
enum StatusOutcome {
    Available(RepoStatus),
    Unavailable,
    TransientError,
}

fn inspect_dir(dir: &Path) -> StatusOutcome {
    match git::status(dir) {
        Ok(status) => StatusOutcome::Available(status),
        Err(ResolveError::NotAGitRepository) => StatusOutcome::Unavailable,
        Err(error) => {
            tracing::debug!(dir = %dir.display(), %error, "cannot read git status");
            StatusOutcome::TransientError
        }
    }
}

fn apply_status(
    tx: &mut WriteTx<'_>,
    key: &str,
    status: Option<RepoStatus>,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let existing = read_existing(tx, key)?;
    match status {
        Some(status) => {
            let record = GitStatusRecord {
                branch: status.branch,
                dirty_count: status.dirty_count,
                ahead: status.ahead,
                behind: status.behind,
                pull_request: existing.and_then(|record| record.pull_request),
            };
            write_record(tx, key, &record, now)
        }
        None => match existing.and_then(|record| record.pull_request) {
            Some(pull_request) => {
                let record = GitStatusRecord {
                    pull_request: Some(pull_request),
                    ..GitStatusRecord::default()
                };
                write_record(tx, key, &record, now)
            }
            None => environment_index::delete(tx, GIT_STATUS_RECORD_KIND, key, now),
        },
    }
}

fn read_existing(tx: &WriteTx<'_>, key: &str) -> rusqlite::Result<Option<GitStatusRecord>> {
    let Some(value) = environment_index::get(tx, GIT_STATUS_RECORD_KIND, key)? else {
        return Ok(None);
    };
    Ok(serde_json::from_value(value).ok())
}

fn write_record(
    tx: &mut WriteTx<'_>,
    key: &str,
    record: &GitStatusRecord,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let index_record = IndexRecord {
        kind: GIT_STATUS_RECORD_KIND.to_owned(),
        key: key.to_owned(),
        value: serde_json::to_value(record).expect("a GitStatusRecord serializes to JSON"),
    };
    if environment_index::upsert(tx, &index_record, now)?.is_err() {
        tracing::error!(
            key,
            "the git_status record is too large for the Environment index"
        );
    }
    Ok(())
}
