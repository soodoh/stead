//! `steady serve`: Steady in the foreground. It is the one entry point under systemd,
//! launchd, a container and `steady start`.

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::ops::ControlFlow;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::panic::resume_unwind;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use stead_protocol::Timestamp;
use stead_protocol::handshake::Build;
use stead_protocol::keepalive;

use crate::attachments::{self, AttachmentFiles};
use crate::build;
use crate::connections::{self, Clock, OpenConnections, Sessions};
use crate::database::{self, Changes, Database, projects as db_projects};
use crate::devices::Devices;
use crate::diagnostics::Diagnostics;
use crate::forge::{self, Forge, github};
use crate::git_status;
use crate::harnesses::{self, Harnesses, Notifications, Notifier};
use crate::keep_awake;
use crate::listener::{self, ConnectionHandler};
use crate::lock::{InstanceLock, LockError};
use crate::logging::{self, LevelHandle};
use crate::mcp::McpServer;
use crate::model_list::{self, ModelLists};
use crate::notifications::clicks::ClickRouter;
use crate::notifications::sink::{self, BackendStatus, MakeSinks, Sink};
use crate::notifications::{self, FactListener};
use crate::paths::{Paths, effective_uid};
use crate::profile::{self, ProfileSource, Variables};
use crate::projects::{self, ProjectContext};
use crate::quota;
use crate::session::{Requests, SteadyRequests};
use crate::settings::files::SettingsFiles;
use crate::settings::sections::Log;
use crate::settings::watch::Watcher;
use crate::settings::{self, status};
use crate::startup::{self, Recovery};
use crate::stop::{CLOSE_GRACE, Shutdown};
use crate::terminals::{self, Terminals, TerminalsRuntime};
use crate::text_generation;
use crate::threads::lifecycle::{self, DeletedThreadSink};
use crate::threads::withdrawals::Withdrawals;
use crate::titles;
use crate::upgrade::Upgrader;
use crate::upgrade::descriptors::Inherited;
use crate::usage_limits;
use crate::view_activity::ViewActivityTracker;
use crate::web::{BoundAddress, WebListener};
use crate::workflows;
use crate::worktrees::cleanup::Cleaner;
use crate::worktrees::{self, Worktrees};

/// `steady serve`'s exit code when another Steady holds the single-instance lock.
/// `stead`'s auto-start treats it as "already running" (EX_TEMPFAIL in sysexits).
pub const ALREADY_RUNNING_EXIT_CODE: u8 = 75;

/// Why `steady serve` stopped.
#[derive(Debug)]
pub enum ServeError {
    /// Another Steady holds the single-instance lock.
    AlreadyRunning,
    /// Anything else, with what Steady was doing.
    Failed(String, io::Error),
}

impl fmt::Display for ServeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ServeError::AlreadyRunning => f.write_str("another Steady is already running"),
            ServeError::Failed(context, error) => write!(f, "cannot {context}: {error}"),
        }
    }
}

impl ServeError {
    /// The process exit code for this error.
    pub fn exit_code(&self) -> u8 {
        match self {
            ServeError::AlreadyRunning => ALREADY_RUNNING_EXIT_CODE,
            ServeError::Failed(..) => 1,
        }
    }
}

fn failed(context: &str) -> impl FnOnce(io::Error) -> ServeError + '_ {
    move |error| ServeError::Failed(context.to_owned(), error)
}

/// How a Steady runs, apart from where. `steady serve` uses the default.
pub struct Options {
    /// The build it says it is, which a client's must match.
    pub build: Build,
    /// Its clock.
    pub clock: Clock,
    /// The requests it answers.
    pub requests: Arc<dyn Requests>,
    /// The migrations that make its database's schema.
    pub migrations: Vec<&'static str>,
    /// The `steady` that runs as the holders' processes.
    pub steady_binary: PathBuf,
    /// The environment that the Harness profiles find their binaries and homes in.
    pub variables: Variables,
    /// How long a client may be [quiet](stead_protocol::keepalive) before Steady closes its
    /// connection.
    pub dead_after: Duration,
    /// How often it refreshes the [git status](crate::git_status) of Projects and Threads.
    pub status_intervals: git_status::StatusIntervals,
    /// The base URL of GitHub's API.
    pub github_api: String,
    /// Steady's caller-bound MCP server.
    pub mcp: Arc<McpServer>,
    /// Hears each notification fact once it is committed, besides the user's
    /// [notifications].
    pub on_notification_fact: FactListener,
    /// Makes the sinks that show the user's notifications.
    pub notification_sinks: MakeSinks,
    /// Receives deleted Thread metadata emitted after each deletion commit.
    pub on_thread_deleted: DeletedThreadSink,
    /// How often to run `agy usage` probes while an `agy` profile is enabled.
    pub agy_usage_interval: Duration,
    /// Maximum wait before re-reading Steady's clock while an auto-archive deadline is armed.
    pub archive_tick: Duration,
    /// Maximum wait before re-reading Steady's clock while waiting for the hourly Worktree
    /// cleanup sweep.
    pub worktree_cleanup_tick: Duration,
    /// How often Steady looks for Attachments that nothing has used for a day.
    pub attachment_sweep_tick: Duration,
    /// Maximum runtime of one text-generation invocation.
    pub text_generation_timeout: Duration,
    /// Maximum runtime of one `model_list` probe (including its version check).
    pub model_list_timeout: Duration,
    /// Whether automatic Turn 1 title generation and refinement are enabled. Production
    /// (`Options::default()`) leaves this `true` so `steady.toml` decides; in-process tests that
    /// don't exercise titling set it to `false`.
    pub auto_titles: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            build: build::current(),
            clock: Arc::new(system_time),
            requests: Arc::new(SteadyRequests),
            migrations: database::MIGRATIONS.to_vec(),
            // It fails only when the system can't say, and then PATH has to do.
            steady_binary: std::env::current_exe().unwrap_or_else(|_| "steady".into()),
            variables: profile::process_variables(),
            dead_after: keepalive::DEAD_AFTER,
            status_intervals: git_status::StatusIntervals::default(),
            github_api: github::API.to_owned(),
            mcp: Arc::new(McpServer::v1()),
            on_notification_fact: notifications::log_facts(),
            notification_sinks: sink::native(),
            on_thread_deleted: lifecycle::log_deleted_sink(),
            agy_usage_interval: quota::DEFAULT_AGY_USAGE_INTERVAL,
            archive_tick: lifecycle::DEFAULT_ARCHIVE_TICK,
            worktree_cleanup_tick: worktrees::cleanup::DEFAULT_CLEANUP_TICK,
            attachment_sweep_tick: attachments::DEFAULT_SWEEP_TICK,
            text_generation_timeout: text_generation::DEFAULT_TIMEOUT,
            model_list_timeout: model_list::DEFAULT_TIMEOUT,
            auto_titles: true,
        }
    }
}

fn system_time() -> Timestamp {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    i64::try_from(millis)
        .ok()
        .and_then(Timestamp::from_unix_millis)
        .expect("the system clock is before the year 10000")
}

/// Makes Steady's directories at `paths` and takes the single-instance lock, which must be
/// held as long as Steady runs.
pub fn acquire(paths: &Paths) -> Result<InstanceLock, ServeError> {
    acquire_or_adopt(paths, None)
}

/// Like [`acquire`], but keeps the lock it `inherited`, if there is one.
fn acquire_or_adopt(paths: &Paths, inherited: Option<OwnedFd>) -> Result<InstanceLock, ServeError> {
    paths
        .prepare()
        .map_err(failed("prepare Steady's directories"))?;
    if let Some(lock) = inherited.and_then(|file| InstanceLock::adopt(file, &paths.lock())) {
        return Ok(lock);
    }
    match InstanceLock::acquire(&paths.lock()) {
        Ok(lock) => Ok(lock),
        Err(LockError::AlreadyRunning) => Err(ServeError::AlreadyRunning),
        Err(LockError::Io(error)) => Err(failed("take the single-instance lock")(error)),
    }
}

/// Runs Steady in the foreground at `paths`: it makes the directories, takes the
/// single-instance lock, starts the log, then runs the recovery start, whose last phase
/// accepts connections until Steady exits. After an upgrade, it goes on with the lock and the
/// listener it `inherited`.
pub fn serve(paths: &Paths, inherited: Inherited) -> Result<(), ServeError> {
    let lock = acquire_or_adopt(paths, inherited.lock)?;
    // Until the settings are loaded.
    let level = Log::default().level;
    let log_level = logging::init(&paths.log(), level).map_err(failed("open the log"))?;
    let build = build::current();
    tracing::info!(
        version = build.version,
        git_sha = build.git_sha,
        pid = std::process::id(),
        runtime_dir = %paths.runtime.display(),
        data_dir = %paths.data.display(),
        state_dir = %paths.state.display(),
        config_dir = %paths.config.display(),
        "steady starting"
    );
    let shutdown = Arc::new(Shutdown::new_for_serve().map_err(failed("create shutdown pipe"))?);
    let _signals = shutdown
        .install_signals()
        .map_err(failed("install signal handlers"))?;
    let mut steady = Steady::new(paths.clone(), lock, Options::default(), shutdown);
    steady.inherited_listener = inherited.local;
    steady.log_level = Some(log_level);
    let result = startup::run(&mut steady).map_err(failed("start"));
    steady.finish_shutdown();
    result
}

/// Runs the same recovery start as [`serve`] on a thread of this process, and returns once
/// Steady accepts connections. It leaves the log to the caller. Steady's own tests use it,
/// to drive a real Steady through `stead-client`.
pub fn start_in_process(
    paths: &Paths,
    lock: InstanceLock,
    options: Options,
) -> Result<RunningSteady, ServeError> {
    let shutdown = Arc::new(Shutdown::new().map_err(failed("create shutdown pipe"))?);
    let mut steady = Steady::new(paths.clone(), lock, options, Arc::clone(&shutdown));
    let (listening, listens) = mpsc::channel();
    steady.listening = Some(listening);
    let thread = thread::Builder::new()
        .name("steady".to_owned())
        .spawn(move || {
            let result = startup::run(&mut steady);
            steady.finish_shutdown();
            result
        })
        .map_err(failed("start"))?;
    // The sender is dropped without a message when the start fails.
    if let Ok(handles) = listens.recv() {
        return Ok(RunningSteady {
            shutdown,
            database: handles.database,
            terminals: handles.terminals,
            worktrees: handles.worktrees,
            view_activity: handles.view_activity,
            sinks: handles.sinks,
            web_address: handles.web_address,
            workflows: handles.workflows,
            thread: Some(thread),
        });
    }
    let error = match thread.join() {
        Ok(Ok(())) => io::Error::other("Steady stopped before it accepted connections"),
        Ok(Err(error)) => error,
        Err(panic) => resume_unwind(panic),
    };
    Err(failed("start")(error))
}

/// A Steady that [`start_in_process`] started. Dropping it stops that Steady: it closes every
/// connection, leaves the Harnesses and non-ephemeral Terminals to their holders, then closes
/// the database and releases the single-instance lock.
pub struct RunningSteady {
    shutdown: Arc<Shutdown>,
    database: Arc<Database>,
    terminals: Arc<Terminals>,
    worktrees: Arc<Worktrees>,
    view_activity: Arc<ViewActivityTracker>,
    sinks: Arc<[Box<dyn Sink>]>,
    web_address: BoundAddress,
    workflows: workflows::Reloader,
    thread: Option<JoinHandle<io::Result<()>>>,
}

impl RunningSteady {
    /// Handle to this Steady's [`Database`], for tests and in-process callers.
    pub fn database(&self) -> &Arc<Database> {
        &self.database
    }

    /// Handle to this Steady's [`Terminals`] manager, for tests and in-process callers.
    pub fn terminals(&self) -> &Arc<Terminals> {
        &self.terminals
    }

    /// Handle to this Steady's [`Worktrees`], for tests and in-process callers.
    pub fn worktrees(&self) -> &Arc<Worktrees> {
        &self.worktrees
    }

    /// Handle to this Steady's [`ViewActivityTracker`], for tests and in-process callers.
    pub fn view_activity(&self) -> &Arc<ViewActivityTracker> {
        &self.view_activity
    }

    /// Whether each way of showing notifications works.
    pub fn notification_backends(&self) -> Vec<BackendStatus> {
        notifications::backends(&self.sinks)
    }

    /// Where this Steady listens on the network now, for tests and in-process callers. That is
    /// `None` when the settings have no address, and while it can't be bound.
    pub fn web_address(&self) -> Option<SocketAddr> {
        self.web_address.get()
    }

    /// Has this Steady load the workflows folder again, for tests and in-process callers.
    pub fn workflows(&self) -> &workflows::Reloader {
        &self.workflows
    }
}

impl Drop for RunningSteady {
    fn drop(&mut self) {
        self.shutdown.abort();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Handles handed back once [`start_in_process`] is accepting connections.
struct StartedHandles {
    database: Arc<Database>,
    terminals: Arc<Terminals>,
    worktrees: Arc<Worktrees>,
    view_activity: Arc<ViewActivityTracker>,
    sinks: Arc<[Box<dyn Sink>]>,
    web_address: BoundAddress,
    workflows: workflows::Reloader,
}

/// Steady's recovery start, and what each phase leaves for the ones after it.
struct Steady {
    // Fields drop in order, so the forge monitor (which cancels shared forge requests) drops
    // before the workflows folder's monitor, the Worktree cleanup monitor, the automatic titles
    // monitor, and then the quota monitor, the auto-archive monitor, the usage-limit monitor, the
    // git status monitor, settings' watcher, the Projects monitor, the Worktrees supervisor, the
    // Harnesses and the Terminals stop before the database closes, and that before the lock is
    // released.
    forge: Option<forge::monitor::Monitor>,
    keep_awake: Option<keep_awake::Monitor>,
    workflows: Option<workflows::Monitor>,
    worktrees_cleanup: Option<worktrees::cleanup::Monitor>,
    titles: Option<titles::Monitor>,
    attachments: Option<attachments::Monitor>,
    attachment_files: Option<Arc<AttachmentFiles>>,
    quota: Option<quota::Monitor>,
    archive: Option<lifecycle::Monitor>,
    usage_limits: Option<usage_limits::Monitor>,
    git_status: Option<git_status::Monitor>,
    projects: Option<projects::Monitor>,
    clones: Arc<projects::Clones>,
    settings: Option<Watcher>,
    settings_files: Arc<SettingsFiles>,
    worktrees_supervisor: Option<worktrees::Supervisor>,
    harnesses: Option<Harnesses>,
    terminals_runtime: Option<TerminalsRuntime>,
    terminals: Option<Arc<Terminals>>,
    worktrees_cleaner: Option<Arc<Cleaner>>,
    forge_client: Option<Arc<dyn Forge>>,
    forge_stopping: Arc<AtomicBool>,
    worktrees: Option<Arc<Worktrees>>,
    view_activity: Arc<ViewActivityTracker>,
    /// After everything that has something to notify of, so that all of it goes out.
    notify: Option<notifications::Monitor>,
    database: Option<Arc<Database>>,
    notifier: Notifier,
    /// Taken by the Harnesses when they start.
    notifications: Option<Notifications>,
    terminal_notifier: terminals::Notifier,
    /// Taken by the Terminals supervisor when it starts.
    terminal_notifications: Option<terminals::Notifications>,
    worktrees_notifier: worktrees::Notifier,
    /// Taken by the Worktrees supervisor when it starts.
    worktrees_notifications: Option<worktrees::Notifications>,
    git_status_notifier: git_status::Notifier,
    /// Taken by the git status monitor when it starts.
    git_status_notifications: Option<git_status::Notifications>,
    forge_notifier: forge::monitor::Notifier,
    /// Taken by the forge monitor when it starts.
    forge_notifications: Option<forge::monitor::Notifications>,
    usage_limits_notifier: usage_limits::Notifier,
    /// Taken by the usage-limit monitor when it starts.
    usage_limits_notifications: Option<usage_limits::Notifications>,
    archive_notifier: lifecycle::Notifier,
    /// Taken by the auto-archive monitor when it starts.
    archive_notifications: Option<lifecycle::Notifications>,
    quota_notifier: quota::Notifier,
    /// Taken by the quota monitor when it starts.
    quota_notifications: Option<quota::Notifications>,
    titles_notifier: titles::Notifier,
    /// Taken by the titles worker when it starts.
    titles_notifications: Option<titles::Notifications>,
    keep_awake_notifier: keep_awake::Notifier,
    /// Taken by the keep-awake monitor when it starts.
    keep_awake_notifications: Option<keep_awake::Notifications>,
    notify_notifier: notifications::Notifier,
    /// Taken by the notification monitor when it starts.
    notify_notifications: Option<notifications::Notifications>,
    /// Where notifications go, once the monitor has started.
    sinks: Arc<[Box<dyn Sink>]>,
    clicks: Arc<ClickRouter>,
    connections: OpenConnections,
    devices: Arc<Devices>,
    withdrawals: Arc<Withdrawals>,
    paths: Paths,
    options: Options,
    /// Told once connections are accepted.
    listening: Option<Sender<StartedHandles>>,
    shutdown: Arc<Shutdown>,
    /// Changes the log's level, if this Steady has the log. Taken by the settings.
    log_level: Option<LevelHandle>,
    /// The listener of the Steady that upgraded into this one.
    inherited_listener: Option<OwnedFd>,
    /// Holds the single-instance lock.
    upgrader: Arc<Upgrader>,
}

impl Steady {
    fn new(paths: Paths, lock: InstanceLock, options: Options, shutdown: Arc<Shutdown>) -> Self {
        let (notifier, notifications) = harnesses::notifier();
        let (terminal_notifier, terminal_notifications) = terminals::notifier();
        let (git_status_notifier, git_status_notifications) = git_status::notifier();
        let (forge_notifier, forge_notifications) = forge::monitor::notifier();
        let (worktrees_notifier, worktrees_notifications) = worktrees::notifier();
        let (usage_limits_notifier, usage_limits_notifications) = usage_limits::notifier();
        let (archive_notifier, archive_notifications) = lifecycle::notifier();
        let (quota_notifier, quota_notifications) = quota::notifier();
        let (titles_notifier, titles_notifications) = titles::notifier();
        let (notify_notifier, notify_notifications) = notifications::notifier();
        let (keep_awake_notifier, keep_awake_notifications) = keep_awake::notifier();
        let view_activity = Arc::<ViewActivityTracker>::default();
        let clicks = Arc::new(ClickRouter::new(Arc::clone(&view_activity)));
        let settings_files =
            SettingsFiles::new(paths.settings(), paths.secrets(), settings::registry());
        Self {
            forge: None,
            keep_awake: None,
            workflows: None,
            worktrees_cleanup: None,
            notify: None,
            titles: None,
            attachments: None,
            attachment_files: None,
            quota: None,
            archive: None,
            usage_limits: None,
            git_status: None,
            projects: None,
            clones: Arc::default(),
            settings: None,
            settings_files: Arc::new(settings_files),
            worktrees_supervisor: None,
            harnesses: None,
            terminals_runtime: None,
            terminals: None,
            worktrees_cleaner: None,
            forge_client: None,
            forge_stopping: Arc::default(),
            worktrees: None,
            view_activity,
            database: None,
            notifier,
            notifications: Some(notifications),
            terminal_notifier,
            terminal_notifications: Some(terminal_notifications),
            worktrees_notifier,
            worktrees_notifications: Some(worktrees_notifications),
            git_status_notifier,
            git_status_notifications: Some(git_status_notifications),
            forge_notifier,
            forge_notifications: Some(forge_notifications),
            usage_limits_notifier,
            usage_limits_notifications: Some(usage_limits_notifications),
            archive_notifier,
            archive_notifications: Some(archive_notifications),
            quota_notifier,
            quota_notifications: Some(quota_notifications),
            titles_notifier,
            titles_notifications: Some(titles_notifications),
            keep_awake_notifier,
            keep_awake_notifications: Some(keep_awake_notifications),
            notify_notifier,
            notify_notifications: Some(notify_notifications),
            sinks: Arc::new([]),
            clicks,
            connections: OpenConnections::default(),
            devices: Arc::default(),
            withdrawals: Arc::default(),
            paths,
            options,
            listening: None,
            shutdown: Arc::clone(&shutdown),
            log_level: None,
            inherited_listener: None,
            upgrader: Arc::new(Upgrader::with_shutdown(lock, shutdown)),
        }
    }

    fn finish_shutdown(&mut self) {
        if !self.shutdown.stop_all() {
            return;
        }
        // Snapshot profiles before tearing down the settings watcher, then drop every monitor,
        // Harness runner, and Terminal runner before stopping holders so nothing reacts to holder
        // exits or spawns new holders while we tear them down.
        let profiles = self.settings.as_ref().map(|_| self.profiles().current());
        self.forge = None;
        self.keep_awake = None;
        self.workflows = None;
        self.worktrees_cleanup = None;
        self.titles = None;
        self.attachments = None;
        self.attachment_files = None;
        self.quota = None;
        self.archive = None;
        self.usage_limits = None;
        self.git_status = None;
        self.projects = None;
        self.settings = None;
        self.worktrees_supervisor = None;
        self.harnesses = None;
        self.terminals_runtime = None;
        self.terminals = None;
        self.worktrees_cleaner = None;
        self.worktrees = None;
        self.notify = None;
        if let (Some(database), Some(profiles)) = (&self.database, profiles) {
            let now = (self.options.clock)();
            if let Err(error) = crate::stop::stop_all_holders(&self.paths, database, profiles, now)
            {
                tracing::error!(%error, "failed to stop all holders");
            }
        }
    }

    fn profiles(&self) -> ProfileSource {
        let settings = self.settings.as_ref().expect("the settings are loaded");
        ProfileSource {
            settings: settings.settings().clone(),
            files: Arc::clone(&self.settings_files),
            variables: Arc::clone(&self.options.variables),
        }
    }
}

impl Recovery for Steady {
    fn open_database(&mut self) -> io::Result<()> {
        let connections = self.connections.clone();
        let devices = Arc::clone(&self.devices);
        let notifier = self.notifier.clone();
        let terminal_notifier = self.terminal_notifier.clone();
        let git_status_notifier = self.git_status_notifier.clone();
        let forge_notifier = self.forge_notifier.clone();
        let worktrees_notifier = self.worktrees_notifier.clone();
        let usage_limits_notifier = self.usage_limits_notifier.clone();
        let archive_notifier = self.archive_notifier.clone();
        let quota_notifier = self.quota_notifier.clone();
        let titles_notifier = self.titles_notifier.clone();
        let notify_notifier = self.notify_notifier.clone();
        let keep_awake_notifier = self.keep_awake_notifier.clone();
        let on_notification_fact = Arc::clone(&self.options.on_notification_fact);
        let on_thread_deleted = Arc::clone(&self.options.on_thread_deleted);
        let settings_files = Arc::clone(&self.settings_files);
        let withdrawals = Arc::clone(&self.withdrawals);
        let database = Database::open(
            &self.paths.database(),
            &self.paths.progress_note(),
            &self.options.migrations,
            (self.options.clock)(),
            move |changes: &Changes| {
                devices.on_commit(changes);
                for &device_id in &changes.revoked_devices {
                    connections.device_revoked(device_id);
                }
                if let Some(paths) = &changes.project_paths {
                    settings_files.set_projects(paths.clone());
                }
                for fact in &changes.notification_facts {
                    on_notification_fact(fact.clone());
                    notify_notifier.fact(fact.clone());
                }
                for deleted in &changes.deleted_thread_events {
                    on_thread_deleted(deleted.clone());
                    notify_notifier.thread_deleted(&deleted.thread_id);
                    notifier.thread_deleted(deleted.clone());
                }
                if changes.index || !changes.logs.is_empty() {
                    keep_awake_notifier.changed();
                }
                connections.logs_changed(&changes.logs);
                if changes.index {
                    connections.index_changed();
                    forge_notifier.index_changed();
                    notify_notifier.index_changed();
                }
                for thread_id in &changes.outboxes {
                    notifier.command_accepted(thread_id);
                }
                for thread_id in &changes.deleted_threads {
                    if !changes
                        .deleted_thread_events
                        .iter()
                        .any(|deleted| &deleted.thread_id == thread_id)
                    {
                        notifier.thread_deleted(lifecycle::DeletedThread {
                            thread_id: thread_id.clone(),
                            worktree_id: None,
                            remove_worktree: false,
                        });
                    }
                }
                for terminal_id in &changes.deleted_terminals {
                    terminal_notifier.terminal_deleted(terminal_id);
                }
                if changes.git_targets_changed {
                    git_status_notifier.targets_changed();
                }
                if changes.worktrees {
                    worktrees_notifier.changed();
                }
                if changes.withdrawals_settled {
                    withdrawals.settled();
                }
                if changes.usage_limits_changed {
                    usage_limits_notifier.changed();
                }
                if changes.recheck_archive {
                    archive_notifier.changed();
                }
                if changes.quota_changed {
                    quota_notifier.changed();
                }
                if changes.titles_changed {
                    titles_notifier.changed();
                }
            },
        )
        .map_err(io::Error::other)?;
        self.database = Some(Arc::new(database));
        Ok(())
    }

    fn load_settings(&mut self) -> io::Result<()> {
        let database = Arc::clone(self.database.as_ref().expect("the database is open"));
        let clock = Arc::clone(&self.options.clock);
        projects::reconcile(&database, clock(), &self.upgrader).map_err(io::Error::other)?;
        let project_paths = database
            .read(db_projects::paths)
            .map_err(io::Error::other)?;
        self.settings_files.set_projects(project_paths);
        let file = self.paths.settings();
        let watcher_database = Arc::clone(&database);
        let watcher_clock = Arc::clone(&clock);
        let watcher = Watcher::start(Arc::clone(&self.settings_files), move |error| {
            status::publish(&watcher_database, &file, error, watcher_clock());
        })?;
        if let Some(log_level) = self.log_level.take() {
            watcher
                .settings()
                .subscribe(move |settings| log_level.set(settings.get::<Log>().level));
        }
        let reloader = watcher.reloader();
        self.settings = Some(watcher);
        self.projects = Some(projects::Monitor::start(
            Arc::clone(&database),
            Arc::clone(&clock),
            self.profiles(),
            reloader,
            Arc::clone(&self.clones),
            Arc::clone(&self.upgrader),
        )?);
        let git_status_notifications = self
            .git_status_notifications
            .take()
            .expect("the phase runs once");
        self.git_status = Some(git_status::Monitor::start(
            Arc::clone(&database),
            Arc::clone(&clock),
            self.profiles(),
            Arc::clone(&self.view_activity),
            Arc::clone(&self.upgrader),
            self.options.status_intervals,
            &self.git_status_notifier,
            git_status_notifications,
        )?);
        let forge_notifications = self
            .forge_notifications
            .take()
            .expect("the phase runs once");
        let forge_client: Arc<dyn Forge> = Arc::new(github::GitHub::new(
            &self.options.github_api,
            Arc::clone(&clock),
            Arc::clone(&self.options.variables),
            Arc::clone(&self.upgrader),
            Arc::clone(&self.forge_stopping),
        ));
        self.forge = Some(forge::monitor::Monitor::start(
            forge::monitor::Context {
                database,
                clock,
                settings: self.profiles().settings,
                view_activity: Arc::clone(&self.view_activity),
                upgrader: Arc::clone(&self.upgrader),
                forge: Arc::clone(&forge_client),
                is_stopping: Arc::clone(&self.forge_stopping),
            },
            &self.forge_notifier,
            forge_notifications,
        )?);
        self.forge_client = Some(forge_client);
        Ok(())
    }

    fn recover_holders(&mut self) -> io::Result<()> {
        let database = self.database.as_ref().expect("the database is open");
        let notifications = self.notifications.take().expect("the phase runs once");
        let worktrees = Worktrees::new(worktrees::Context {
            database: Arc::clone(database),
            clock: Arc::clone(&self.options.clock),
            paths: self.paths.clone(),
            profiles: self.profiles(),
            upgrader: Arc::clone(&self.upgrader),
            requests: Arc::clone(&self.clones),
        });
        let worktrees = Arc::new(worktrees.map_err(io::Error::other)?);
        let files = AttachmentFiles::new(Arc::clone(database)).map_err(io::Error::other)?;
        let files = Arc::new(files);
        self.attachment_files = Some(Arc::clone(&files));
        let context = harnesses::Context {
            database: Arc::clone(database),
            clock: Arc::clone(&self.options.clock),
            paths: self.paths.clone(),
            steady_binary: self.options.steady_binary.clone(),
            profiles: self.profiles(),
            upgrader: Arc::clone(&self.upgrader),
            worktrees: Arc::clone(&worktrees),
            mcp: Arc::clone(&self.options.mcp),
            attachment_files: files,
            auto_titles: self.options.auto_titles,
        };
        self.harnesses = Some(Harnesses::recover(context, &self.notifier, notifications)?);
        let notifier = self.notifier.clone();
        let settings = self.settings.as_ref().expect("the settings are loaded");
        settings
            .settings()
            .subscribe(move |_| notifier.settings_changed());

        let terminal_notifications = self
            .terminal_notifications
            .take()
            .expect("the phase runs once");
        let terminal_context = terminals::Context {
            database: Arc::clone(database),
            clock: Arc::clone(&self.options.clock),
            paths: self.paths.clone(),
            steady_binary: self.options.steady_binary.clone(),
            profiles: self.profiles(),
            upgrader: Arc::clone(&self.upgrader),
            worktrees: Arc::clone(&worktrees),
        };
        let (runtime, terminals) = TerminalsRuntime::recover(
            terminal_context,
            &self.terminal_notifier,
            terminal_notifications,
        )?;
        self.terminals_runtime = Some(runtime);
        let worktrees_notifications = self
            .worktrees_notifications
            .take()
            .expect("the phase runs once");
        self.worktrees_supervisor = Some(worktrees::Supervisor::start(
            Arc::clone(&worktrees),
            Arc::clone(&terminals),
            &self.worktrees_notifier,
            worktrees_notifications,
        )?);
        let forge_client = Arc::clone(
            self.forge_client
                .as_ref()
                .expect("the forge client is created"),
        );
        self.worktrees_cleaner = Some(Arc::new(Cleaner::new(
            Arc::clone(&worktrees),
            forge_client,
            Arc::clone(&self.forge_stopping),
        )));
        self.terminals = Some(terminals);
        self.worktrees = Some(worktrees);
        Ok(())
    }

    fn resume(&mut self) -> io::Result<()> {
        let database = self.database.as_ref().expect("the database is open");
        let harnesses = self.harnesses.as_ref().expect("the holders are recovered");
        harnesses.resume(database).map_err(io::Error::other)?;
        let profiles = self.profiles().current();
        let now = (self.options.clock)();
        database
            .write(move |tx| {
                crate::database::search::backfill(tx)?;
                crate::threads::index::publish_all(tx, &profiles, now)?;
                crate::database::open_requests::publish_all(tx, now)?;
                crate::database::open_items::publish_all(tx, now)?;
                crate::database::quota::publish_all(tx, &profiles, now)
            })
            .map_err(io::Error::other)?;
        let usage_limits_notifications = self
            .usage_limits_notifications
            .take()
            .expect("the phase runs once");
        self.usage_limits = Some(usage_limits::Monitor::start(
            Arc::clone(database),
            Arc::clone(&self.options.clock),
            self.profiles(),
            &self.usage_limits_notifier,
            usage_limits_notifications,
        )?);
        let archive_notifications = self
            .archive_notifications
            .take()
            .expect("the phase runs once");
        self.archive = Some(lifecycle::Monitor::start(
            lifecycle::Context {
                database: Arc::clone(database),
                clock: Arc::clone(&self.options.clock),
                settings: self.profiles().settings,
                profiles: self.profiles(),
                tick: self.options.archive_tick,
            },
            &self.archive_notifier,
            archive_notifications,
        )?);
        let quota_notifications = self
            .quota_notifications
            .take()
            .expect("the phase runs once");
        self.quota = Some(quota::Monitor::start(
            quota::Context {
                database: Arc::clone(database),
                clock: Arc::clone(&self.options.clock),
                profiles: self.profiles(),
                upgrader: Arc::clone(&self.upgrader),
                agy_usage_interval: self.options.agy_usage_interval,
            },
            &self.quota_notifier,
            quota_notifications,
        )?);
        let cleaner = Arc::clone(
            self.worktrees_cleaner
                .as_ref()
                .expect("the Worktrees cleaner is created"),
        );
        self.worktrees_cleanup = Some(worktrees::cleanup::Monitor::start(
            cleaner,
            Arc::clone(&self.options.clock),
            self.options.worktree_cleanup_tick,
        )?);
        let files = self.attachment_files.as_ref();
        self.attachments = Some(attachments::Monitor::start(
            Arc::clone(files.expect("the holders are recovered")),
            Arc::clone(&self.options.clock),
            self.options.attachment_sweep_tick,
        )?);
        let titles_notifications = self
            .titles_notifications
            .take()
            .expect("the phase runs once");
        self.titles = Some(titles::Monitor::start(
            titles::Context {
                generation: text_generation::Context {
                    database: Arc::clone(database),
                    paths: self.paths.clone(),
                    steady_binary: self.options.steady_binary.clone(),
                    profiles: self.profiles(),
                    upgrader: Arc::clone(&self.upgrader),
                    clock: Arc::clone(&self.options.clock),
                    timeout: self.options.text_generation_timeout,
                },
                auto_titles: self.options.auto_titles,
            },
            &self.titles_notifier,
            titles_notifications,
        )?);
        let (clicks, clock) = (Arc::clone(&self.clicks), Arc::clone(&self.options.clock));
        let on_click = Arc::new(move |click| clicks.clicked(click, clock()));
        let sink_context = sink::SinkContext {
            on_click,
            paths: self.paths.clone(),
            steady_binary: self.options.steady_binary.clone(),
            variables: Arc::clone(&self.options.variables),
        };
        self.sinks = (self.options.notification_sinks)(sink_context).into();
        let notify_notifications = self
            .notify_notifications
            .take()
            .expect("the phase runs once");
        self.notify = Some(notifications::Monitor::start(
            notifications::Context {
                database: Arc::clone(database),
                clock: Arc::clone(&self.options.clock),
                settings: self.profiles().settings,
                view_activity: Arc::clone(&self.view_activity),
                sinks: Arc::clone(&self.sinks),
            },
            &self.notify_notifier,
            notify_notifications,
        )?);
        self.workflows = Some(workflows::Monitor::start(workflows::Context {
            database: Arc::clone(database),
            clock: Arc::clone(&self.options.clock),
            settings: self.profiles().settings,
            variables: Arc::clone(&self.options.variables),
            upgrader: Arc::clone(&self.upgrader),
            paths: self.paths.clone(),
            steady_binary: self.options.steady_binary.clone(),
        })?);
        let keep_awake_notifications = self
            .keep_awake_notifications
            .take()
            .expect("the phase runs once");
        let settings = self.profiles().settings;
        let notifier = self.keep_awake_notifier.clone();
        settings.subscribe(move |_| notifier.changed());
        self.keep_awake = Some(keep_awake::Monitor::start(
            keep_awake::Context {
                database: Arc::clone(database),
                settings,
                upgrader: Arc::clone(&self.upgrader),
                variables: Arc::clone(&self.options.variables),
            },
            &self.keep_awake_notifier,
            keep_awake_notifications,
        )?);
        Ok(())
    }

    fn accept(&mut self) -> io::Result<()> {
        let database = self.database.as_ref().expect("the database is open");
        let settings = self.settings.as_ref().expect("the settings are loaded");
        let workflows = self.workflows.as_ref().expect("the work is resumed");
        let terminals = Arc::clone(
            self.terminals
                .as_ref()
                .expect("the Terminals are recovered"),
        );
        let worktrees = self.worktrees.as_ref().expect("the holders are recovered");
        let worktrees = Arc::clone(worktrees);
        let cleaner = Arc::clone(
            self.worktrees_cleaner
                .as_ref()
                .expect("the Worktrees cleaner is created"),
        );
        let projects = ProjectContext {
            database: Arc::clone(database),
            settings: Arc::clone(&self.settings_files),
            profiles: self.profiles(),
            settings_reloader: settings.reloader(),
            clones: Arc::clone(&self.clones),
            upgrader: Arc::clone(&self.upgrader),
        };
        // Dropped after both listeners below, so neither starts a session once these are closed.
        let sessions = Arc::new(Sessions::new(connections::Context {
            build: self.options.build.clone(),
            clock: Arc::clone(&self.options.clock),
            requests: Arc::clone(&self.options.requests),
            database: Arc::clone(database),
            devices: Arc::clone(&self.devices),
            settings: Arc::clone(&self.settings_files),
            projects,
            terminals: Arc::clone(&terminals),
            worktrees: Arc::clone(&worktrees),
            cleaner,
            attachment_files: Arc::clone(
                self.attachment_files
                    .as_ref()
                    .expect("the holders are recovered"),
            ),
            view_activity: Arc::clone(&self.view_activity),
            clicks: Arc::clone(&self.clicks),
            profiles: self.profiles(),
            model_lists: Arc::new(ModelLists::new(
                Arc::clone(database),
                self.profiles(),
                Arc::clone(&self.upgrader),
                Arc::clone(&self.options.clock),
                self.options.model_list_timeout,
            )),
            diagnostics: Arc::new(Diagnostics {
                build: self.options.build.clone(),
                paths: self.paths.clone(),
                database: Arc::clone(database),
                profiles: self.profiles(),
                upgrader: Arc::clone(&self.upgrader),
                sinks: Arc::clone(&self.sinks),
            }),
            connections: self.connections.clone(),
            withdrawals: Arc::clone(&self.withdrawals),
            upgrader: Arc::clone(&self.upgrader),
            shutdown: Arc::clone(&self.shutdown),
            dead_after: self.options.dead_after,
        }));
        let mut handler = Handler {
            sessions: Arc::clone(&sessions),
            shutdown: Arc::clone(&self.shutdown),
        };
        let socket = self.paths.socket();
        let inherited = self
            .inherited_listener
            .take()
            .and_then(|listener| listener::adopt(listener, &socket));
        let is_inherited = inherited.is_some();
        let listener = match inherited {
            Some(listener) => listener,
            None => listener::bind(&socket)?,
        };
        let listener = self.upgrader.listen(listener);
        tracing::info!(socket = %socket.display(), inherited = is_inherited, "listening");
        let web = WebListener::start(
            settings.settings(),
            Arc::clone(&self.options.variables),
            Arc::clone(&sessions),
            Arc::clone(&self.upgrader),
        )?;
        if let Some(listening) = self.listening.take() {
            let _ = listening.send(StartedHandles {
                database: Arc::clone(database),
                terminals,
                worktrees,
                view_activity: Arc::clone(&self.view_activity),
                sinks: Arc::clone(&self.sinks),
                web_address: web.address(),
                workflows: workflows.reloader(),
            });
        }
        let result = listener::serve(
            listener,
            &self.upgrader,
            &self.shutdown,
            effective_uid(),
            &mut handler,
        );
        // Stop accepting network connections before closing existing sessions so no new session
        // starts after the close-reason broadcast. Hold off upgrades so a `SIGTERM`/`SIGINT`
        // racing an in-flight `execve` never sends `stopped_on_request` before `execve` succeeds.
        drop(web);
        drop(handler);
        if let Some(reason) = self.shutdown.close_reason() {
            let _stopping = self.upgrader.hold_off();
            self.connections.close_all_with_reason(reason, CLOSE_GRACE);
        }
        drop(sessions);
        result
    }
}

/// Runs a session on each admitted connection, until Steady is stopping.
struct Handler {
    sessions: Arc<Sessions>,
    shutdown: Arc<Shutdown>,
}

impl ConnectionHandler for Handler {
    fn handle(&mut self, stream: UnixStream) -> ControlFlow<()> {
        if self.shutdown.is_stopping() {
            return ControlFlow::Break(());
        }
        tracing::debug!("connection admitted");
        if let Err(error) = self.sessions.start(stream) {
            tracing::error!(%error, "cannot serve a connection");
        }
        ControlFlow::Continue(())
    }
}
