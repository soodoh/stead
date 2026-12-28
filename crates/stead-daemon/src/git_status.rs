//! Background git status publishing and fetch-while-viewed scheduling.
//!
//! Computes live `git_status` Environment index records (branch, dirty count, ahead/behind, and a
//! preserved pull request badge slot) for every Project and Thread directory, and runs `git fetch`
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
use crate::upgrade::Upgrader;
use crate::view_activity::ViewActivityTracker;

/// How often local `git status` refreshes for Project and Thread directories.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatusIntervals {
    /// For a directory that is viewed.
    pub viewed: Duration,
    /// For every directory, viewed or not.
    pub unviewed: Duration,
}

impl Default for StatusIntervals {
    fn default() -> Self {
        Self {
            viewed: Duration::from_secs(1),
            unviewed: Duration::from_secs(5),
        }
    }
}

/// Maximum number of concurrent background `git fetch` threads so one slow remote cannot stall
/// other viewed repositories.
const MAX_CONCURRENT_FETCHES: usize = 4;

/// Canonical repository key used to deduplicate `git fetch` across a Project and its Worktrees.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct RepoKey(PathBuf);

/// Events that wake the [`Monitor`] thread.
enum Event {
    /// A Project or Thread was created, moved, or changed missing/present state.
    TargetsChanged,
    /// A Project or Thread gained its first viewer or lost its last.
    ViewsChanged,
    /// `git.fetch_interval` changed in `steady.toml`.
    SettingsChanged,
    /// A background `git fetch` completed (successfully, failed, or cancelled) for this repo.
    FetchFinished(RepoKey),
    /// Stop the monitor and cancel all in-flight fetches.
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
/// [`links`](crate::database::links) calls it for a Thread's pull requests.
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
    /// Starts the git status monitor thread.
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a separate dependency or setting of the monitor"
    )]
    pub fn start(
        database: Arc<Database>,
        clock: Clock,
        profiles: ProfileSource,
        view_activity: Arc<ViewActivityTracker>,
        upgrader: Arc<Upgrader>,
        status_intervals: StatusIntervals,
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
        let loop_stopping = Arc::clone(&stopping);
        let loop_tx = tx.clone();
        let thread = thread::Builder::new()
            .name("steady-git-status".to_owned())
            .spawn(move || {
                let mut state = MonitorState {
                    database,
                    clock,
                    profiles,
                    view_activity,
                    upgrader,
                    status_intervals,
                    event_tx: loop_tx,
                    stopping: loop_stopping,
                    last_fetch_attempt: BTreeMap::new(),
                    in_flight: BTreeMap::new(),
                    repo_keys_by_dir: BTreeMap::new(),
                };
                state.run(rx);
                state.cancel_and_join_all_fetches();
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

struct InFlightFetch {
    cancel: Arc<AtomicBool>,
    handle: JoinHandle<()>,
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

impl Target {
    fn is_viewed(
        &self,
        viewed_projects: &BTreeSet<ProjectId>,
        viewed_threads: &BTreeSet<ThreadId>,
    ) -> bool {
        match &self.key {
            TargetKey::Project(id) => viewed_projects.contains(id),
            TargetKey::Thread(id) => viewed_threads.contains(id),
        }
    }
}

struct StatusTimers {
    intervals: StatusIntervals,
    next_unviewed: Instant,
    next_viewed: Option<Instant>,
}

impl StatusTimers {
    fn new(intervals: StatusIntervals, now: Instant, has_viewed: bool) -> Self {
        Self {
            intervals,
            next_unviewed: now + intervals.unviewed,
            next_viewed: has_viewed
                .then(|| now.checked_add(intervals.viewed))
                .flatten(),
        }
    }

    fn reset_all(&mut self, after: Instant, has_viewed: bool) {
        self.next_unviewed = after + self.intervals.unviewed;
        self.reset_viewed(after, has_viewed);
    }

    fn reset_viewed(&mut self, after: Instant, has_viewed: bool) {
        self.next_viewed = has_viewed
            .then(|| after.checked_add(self.intervals.viewed))
            .flatten();
    }

    fn earliest(&self, next_fetch: Option<Instant>) -> Instant {
        [Some(self.next_unviewed), self.next_viewed, next_fetch]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(self.next_unviewed)
    }
}

struct MonitorState {
    database: Arc<Database>,
    clock: Clock,
    profiles: ProfileSource,
    view_activity: Arc<ViewActivityTracker>,
    upgrader: Arc<Upgrader>,
    status_intervals: StatusIntervals,
    event_tx: Sender<Event>,
    stopping: Arc<AtomicBool>,
    /// When the last fetch attempt was dispatched per resolved repository key.
    last_fetch_attempt: BTreeMap<RepoKey, Instant>,
    /// Repositories with a fetch currently running, paired with their cancellation handle.
    in_flight: BTreeMap<RepoKey, InFlightFetch>,
    /// Cached canonical common repo root per working directory (`None` when confirmed non-git),
    /// cleared when targets change or when a previously non-git directory reports a valid status.
    repo_keys_by_dir: BTreeMap<PathBuf, Option<RepoKey>>,
}

impl MonitorState {
    fn run(&mut self, rx: mpsc::Receiver<Event>) {
        let mut targets = self.load_targets();
        let mut timers = StatusTimers::new(self.status_intervals, Instant::now(), false);
        self.refresh_all(&targets, &mut timers);
        let mut next_fetch = self.dispatch_due_fetches(&targets);

        loop {
            if self.stopping.load(Ordering::SeqCst) {
                return;
            }
            let wait = timers
                .earliest(next_fetch)
                .saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(first) => {
                    let mut reload_targets = false;
                    let mut refresh_viewed = false;
                    let mut check_fetches = false;
                    let mut finished_repos = BTreeSet::new();
                    let mut classify = |event| {
                        match event {
                            Event::Stop => return true,
                            Event::TargetsChanged => {
                                reload_targets = true;
                                check_fetches = true;
                            }
                            Event::ViewsChanged => {
                                refresh_viewed = true;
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
                        if let Some(flight) = self.in_flight.remove(repo_key) {
                            let _ = flight.handle.join();
                        }
                    }
                    if reload_targets {
                        self.repo_keys_by_dir.clear();
                        targets = self.load_targets();
                        self.refresh_all(&targets, &mut timers);
                    } else if refresh_viewed {
                        let (viewed_projects, viewed_threads) = self.view_activity.viewed_targets();
                        let filter = if finished_repos.is_empty() {
                            Filter::Viewed(&viewed_projects, &viewed_threads)
                        } else {
                            Filter::ViewedOrRepos(
                                &viewed_projects,
                                &viewed_threads,
                                &finished_repos,
                            )
                        };
                        self.refresh_statuses(&targets, filter);
                        let has_viewed = targets
                            .iter()
                            .any(|t| t.is_viewed(&viewed_projects, &viewed_threads));
                        timers.reset_viewed(Instant::now(), has_viewed);
                    } else if !finished_repos.is_empty() {
                        self.refresh_statuses(&targets, Filter::Repos(&finished_repos));
                    }
                    if check_fetches || !finished_repos.is_empty() {
                        next_fetch = self.dispatch_due_fetches(&targets);
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {
                    let now = Instant::now();
                    if now >= timers.next_unviewed {
                        targets = self.load_targets();
                        self.refresh_all(&targets, &mut timers);
                    } else if timers.next_viewed.is_some_and(|at| now >= at) {
                        let (viewed_projects, viewed_threads) = self.view_activity.viewed_targets();
                        let has_viewed = targets
                            .iter()
                            .any(|t| t.is_viewed(&viewed_projects, &viewed_threads));
                        if has_viewed {
                            self.refresh_statuses(
                                &targets,
                                Filter::Viewed(&viewed_projects, &viewed_threads),
                            );
                        }
                        timers.reset_viewed(Instant::now(), has_viewed);
                    }
                    next_fetch = self.dispatch_due_fetches(&targets);
                }
            }
        }
    }

    fn refresh_all(&mut self, targets: &[Target], timers: &mut StatusTimers) {
        self.refresh_statuses(targets, Filter::All);
        let has_viewed = self.has_live_viewed_target(targets);
        timers.reset_all(Instant::now(), has_viewed);
    }

    fn cancel_and_join_all_fetches(&mut self) {
        for (_, flight) in std::mem::take(&mut self.in_flight) {
            flight.cancel.store(true, Ordering::SeqCst);
            let _ = flight.handle.join();
        }
    }

    fn has_live_viewed_target(&self, targets: &[Target]) -> bool {
        let (viewed_projects, viewed_threads) = self.view_activity.viewed_targets();
        targets
            .iter()
            .any(|target| target.is_viewed(&viewed_projects, &viewed_threads))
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

    fn refresh_statuses(&mut self, targets: &[Target], filter: Filter<'_>) {
        let live_dirs: BTreeSet<&Path> =
            targets.iter().map(|target| target.dir.as_path()).collect();
        self.repo_keys_by_dir
            .retain(|dir, _| live_dirs.contains(dir.as_path()));

        let mut status_cache: BTreeMap<&Path, StatusOutcome> = BTreeMap::new();
        let mut updates = Vec::new();

        for target in targets {
            let selected = match filter {
                Filter::All => true,
                Filter::Viewed(projects, threads) => target.is_viewed(projects, threads),
                Filter::Repos(repos) => self.target_in_repos(target, repos),
                Filter::ViewedOrRepos(projects, threads, repos) => {
                    target.is_viewed(projects, threads) || self.target_in_repos(target, repos)
                }
            };
            if !selected {
                continue;
            }

            let outcome = if target.missing || !target.dir.is_dir() {
                StatusOutcome::Unavailable
            } else {
                status_cache
                    .entry(target.dir.as_path())
                    .or_insert_with(|| inspect_dir(&target.dir, &self.upgrader))
                    .clone()
            };

            let status = match outcome {
                StatusOutcome::Available(status) => {
                    if matches!(self.repo_keys_by_dir.get(&target.dir), Some(None)) {
                        self.repo_keys_by_dir.remove(&target.dir);
                    }
                    Some(status)
                }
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
                if let TargetKey::Thread(id) = &key
                    && let Some(branch) = status.as_ref().and_then(|it| it.branch.as_deref())
                {
                    db_threads::set_branch(tx, id, branch, now)?;
                }
                apply_status(tx, key.as_str(), status, now)?;
            }
            Ok(())
        }) {
            tracing::warn!(%error, "cannot publish git_status records");
        }
    }

    fn target_in_repos(&mut self, target: &Target, repos: &BTreeSet<RepoKey>) -> bool {
        !target.missing
            && target.dir.is_dir()
            && self
                .resolve_repo_key(&target.dir)
                .is_some_and(|key| repos.contains(&key))
    }

    /// Cancels fetches for repos that are no longer viewed, dispatches due `git fetch` jobs
    /// strictly for repositories currently viewed via `view_activity`, and returns the earliest
    /// future instant when another fetch becomes due.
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
        let mut viewed_repos: BTreeMap<RepoKey, BTreeSet<PathBuf>> = BTreeMap::new();
        for target in targets {
            if !target.is_viewed(&viewed_projects, &viewed_threads)
                || target.missing
                || !target.dir.is_dir()
            {
                continue;
            }
            let Some(repo_key) = self.resolve_repo_key(&target.dir) else {
                continue;
            };
            viewed_repos
                .entry(repo_key)
                .or_default()
                .insert(target.dir.clone());
        }

        // Cancel any in-flight fetch whose repository is no longer viewed.
        for (repo_key, flight) in &self.in_flight {
            if !viewed_repos.contains_key(repo_key) {
                flight.cancel.store(true, Ordering::SeqCst);
            }
        }

        let home = (self.profiles.variables)("HOME");
        let mut next_due: Option<Instant> = None;
        for (repo_key, dirs) in viewed_repos {
            if self.in_flight.contains_key(&repo_key) {
                continue;
            }
            if let Some(&last) = self.last_fetch_attempt.get(&repo_key) {
                // Cooldown entries retained above are still within `interval`, even when
                // `last.checked_add(interval)` overflows `Instant`.
                if let Some(due_at) = last.checked_add(interval)
                    && now < due_at
                {
                    next_due = Some(next_due.map_or(due_at, |earliest| earliest.min(due_at)));
                }
                continue;
            }
            if self.in_flight.len() >= MAX_CONCURRENT_FETCHES {
                continue;
            }
            let cancel = Arc::new(AtomicBool::new(false));
            let job_cancel = Arc::clone(&cancel);
            let job_stopping = Arc::clone(&self.stopping);
            let job_upgrader = Arc::clone(&self.upgrader);
            let job_done = self.event_tx.clone();
            let job_key = repo_key.clone();
            let job_home = home.clone();
            let dirs: Vec<PathBuf> = dirs.into_iter().collect();
            match thread::Builder::new()
                .name("steady-git-fetch".to_owned())
                .spawn(move || {
                    let is_stopping =
                        || job_stopping.load(Ordering::SeqCst) || job_cancel.load(Ordering::SeqCst);
                    if let Err(error) = git::fetch_targets(
                        &dirs,
                        job_home.as_deref(),
                        Some(&job_upgrader),
                        &is_stopping,
                    ) && !is_stopping()
                    {
                        tracing::debug!(
                            repo = %job_key.0.display(),
                            %error,
                            "background git fetch failed"
                        );
                    }
                    let _ = job_done.send(Event::FetchFinished(job_key));
                }) {
                Ok(handle) => {
                    self.in_flight
                        .insert(repo_key.clone(), InFlightFetch { cancel, handle });
                    self.last_fetch_attempt.insert(repo_key, now);
                    if let Some(due_at) = now.checked_add(interval) {
                        next_due = Some(next_due.map_or(due_at, |earliest| earliest.min(due_at)));
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "cannot spawn git fetch thread");
                }
            }
        }
        next_due
    }

    fn resolve_repo_key(&mut self, dir: &Path) -> Option<RepoKey> {
        if let Some(cached) = self.repo_keys_by_dir.get(dir) {
            return cached.clone();
        }
        match git::resolve_repo_with_upgrader(dir, Some(&self.upgrader)) {
            Ok(path) => {
                let key = RepoKey(PathBuf::from(path));
                self.repo_keys_by_dir
                    .insert(dir.to_path_buf(), Some(key.clone()));
                Some(key)
            }
            Err(ResolveError::NotAGitRepository) => {
                self.repo_keys_by_dir.insert(dir.to_path_buf(), None);
                None
            }
            Err(error) => {
                tracing::debug!(dir = %dir.display(), %error, "cannot resolve git repository");
                None
            }
        }
    }
}

enum Filter<'a> {
    All,
    Viewed(&'a BTreeSet<ProjectId>, &'a BTreeSet<ThreadId>),
    Repos(&'a BTreeSet<RepoKey>),
    ViewedOrRepos(
        &'a BTreeSet<ProjectId>,
        &'a BTreeSet<ThreadId>,
        &'a BTreeSet<RepoKey>,
    ),
}

#[derive(Clone)]
enum StatusOutcome {
    Available(RepoStatus),
    Unavailable,
    TransientError,
}

fn inspect_dir(dir: &Path, upgrader: &Upgrader) -> StatusOutcome {
    match git::status(dir, Some(upgrader)) {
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
