//! Terminals: durable PTY-backed Steady objects, ephemeral (`sign_in` and popup) Terminals,
//! latest-activity sizing with `terminal_resync`, palette forwarding from the most recently
//! active client, Restart (`terminal_restart`), and startup holder recovery.
//!
//! Non-ephemeral Terminals belong to a Project (and optionally a Thread), persist in SQLite,
//! and register their PTY holders in the holder registry so they survive View closes and Steady
//! restarts. During M2, any recovered PTY holder speaking an incompatible holder protocol
//! version is left running and marked not attachable.
//!
//! Ephemeral Terminals (popups and sign-in Terminals) may belong to no Project or Thread, are never
//! persisted in SQLite or added to Open items, and end automatically after 10 minutes with no
//! View attached. Their holders are registered like any other, so that the next Steady ends one
//! that a crash or an upgrade left behind.
//!
//! Locks are taken in this order: `palettes`, `entries`, `runner_threads`. What a View does is
//! sent to its Terminal's runner while `entries` is locked, and a runner that ends handles what is
//! left in its inbox under that lock too. So nothing is lost while a Terminal passes from one
//! runner to the next.
//!
//! A request first waits for an earlier copy of itself (`in_flight_requests`), then for its
//! Terminal to have started (`starting`), and takes the locks above only after that.

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use stead_holder::client::{ClientError, HolderClient, HolderSpawnRequest, SpawnSpec};
use stead_holder::paths::{HolderId, HolderPaths};
use stead_holder::protocol::{ColourScheme, PROTOCOL_VERSION, Palette, Rgb};
use stead_protocol::Timestamp;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{ErrorCode, Outcome, RequestError, ResponseBody};
use stead_protocol::server::{DedupeKey, TerminalSnapshot, TerminalViewId};
use stead_protocol::terminal::{
    TerminalColourScheme, TerminalEndReason, TerminalId, TerminalInputFile, TerminalKind,
    TerminalOnExit, TerminalOpen, TerminalPalette, TerminalRecord, TerminalRgb, TerminalSize,
    TerminalState,
};
use stead_protocol::thread_log::ThreadId;

use crate::connections::{Clock, ConnectionId, ViewSink};
use crate::database::holders::{self, Holder, HolderKind, HolderOwner, HolderState};
use crate::database::open_items::{self, TerminalPlacement};
use crate::database::terminals::{self as db_terminals, StoredTerminal, TerminalCommand};
use crate::database::{
    Database, WriteTx, dedupe, projects as db_projects, threads as db_threads,
    worktrees as db_worktrees,
};
use crate::harness_list;
use crate::harnesses;
use crate::paths::Paths;
use crate::profile::{ProfileSource, expand_home};
use crate::random;
use crate::settings::sections::{Harness as HarnessSettings, Terminal as TerminalSettings};
use crate::upgrade::Upgrader;
use crate::worktrees::{Worktrees, removing_message, worktree_failed};

mod open;
mod parked;
mod runner;

use open::{
    InputFileGuard, prepare_open, remove_file_if_present, remove_input_files_for_terminal,
    shell_quote, sweep_stale_input_files, write_input_file,
};
use parked::ParkedViews;
use runner::{
    AttachedView, Closer, HolderLoss, OnFinish, PendingRemoval, RunnerCommand, RunnerEvent,
    RunnerHandle, RunnerInit, RunnerOutcome, SPAWN_GRACE, connect_with_grace, is_gone,
    persist_holder_loss, pty_size, remove_holder_files, remove_terminal_if_present, spawn_runner,
    stop_pty_holder, stop_pty_holder_socket, terminal_environment,
};

/// How long an ephemeral Terminal may stay without any attached View before Steady ends it.
pub const EPHEMERAL_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Initial backoff before retrying a failed database write of a program's exit or a lost holder,
/// or a failed stop of a holder that no Terminal uses.
const END_RETRY_INITIAL: Duration = Duration::from_millis(50);

/// Maximum backoff between those retries.
const END_RETRY_MAX: Duration = Duration::from_secs(5);

/// Default PTY size when a spawn caller does not specify one: 80 columns by 24 rows.
fn default_terminal_size() -> TerminalSize {
    TerminalSize::new(80, 24).expect("80x24 is non-zero")
}

/// Callback invoked once a Terminal ends, for example to look at a Harness profile again after a
/// sign-in.
pub type OnEnded = Box<dyn FnOnce(TerminalEndReason) + Send + 'static>;

/// What the Terminals subsystem works with.
pub struct Context {
    /// The database.
    pub database: Arc<Database>,
    /// Tells the time.
    pub clock: Clock,
    /// Where holders' sockets and spools go.
    pub paths: Paths,
    /// The `steady` binary invoked as `steady hold`.
    pub steady_binary: PathBuf,
    /// Live settings and environment variables.
    pub profiles: ProfileSource,
    /// Held off while a PTY holder is being spawned or restarted.
    pub upgrader: Arc<Upgrader>,
    /// Makes a missing Worktree again that a Terminal is to open in.
    pub worktrees: Arc<Worktrees>,
}

/// Parameters to spawn a new Terminal through a PTY holder.
pub struct SpawnTerminal {
    /// The Project this Terminal belongs to. Required for non-ephemeral Terminals; optional for
    /// ephemeral Terminals.
    pub project_id: Option<ProjectId>,
    /// The Thread this Terminal belongs to, if any.
    pub thread_id: Option<ThreadId>,
    /// Launch working directory (must be an existing absolute directory).
    pub cwd: PathBuf,
    /// What sort of Terminal it is (`shell`, `command`, or `sign_in`).
    pub kind: TerminalKind,
    /// How to launch and Restart the Terminal's program.
    pub command: TerminalCommand,
    /// Whether the Terminal is ephemeral (never persisted or added to Open items, ends after 10
    /// minutes with no View attached).
    pub ephemeral: bool,
    /// What happens when the program exits (`keep` or `close`).
    pub on_exit: TerminalOnExit,
    /// Initial PTY size. Defaults to 80x24 when `None`.
    pub size: Option<TerminalSize>,
    /// Optional placement in the Thread's Open items layout, applied atomically when the Terminal
    /// is created. Refused for ephemeral Terminals or without a `thread_id`.
    pub placement: Option<TerminalPlacement>,
    /// Optional callback invoked once the Terminal ends.
    pub on_ended: Option<OnEnded>,
}

/// Parameters to spawn a Project's Worktree setup command as a Terminal in Open items, opened in a
/// new Tab of the Thread if there is one.
pub struct SpawnWorktreeSetup {
    /// The Project this Worktree belongs to.
    pub project_id: ProjectId,
    /// The Thread whose Worktree is being set up, which gets the new Tab. Without one, the Terminal
    /// is only among the Project's Open items.
    pub thread_id: Option<ThreadId>,
    /// The Worktree that is recorded as being set up in this Terminal, by its
    /// [id](crate::database::worktrees::StoredWorktree::id).
    pub worktree_id: Option<i64>,
    /// The Worktree's absolute directory on disk.
    pub cwd: PathBuf,
    /// The `worktree.setup_command` shell string, run via `<shell> -lc <command>`.
    pub command: String,
    /// What happens when the setup command exits (`Keep` by default so output stays visible).
    pub on_exit: TerminalOnExit,
    /// Optional name for the setup Tab.
    pub tab_name: Option<String>,
    /// Initial PTY size. Defaults to 80x24 when `None`.
    pub size: Option<TerminalSize>,
    /// Optional callback invoked once the setup command ends.
    pub on_ended: Option<OnEnded>,
}

/// Shared, rename-aware profile slug for an open or pending-removal sign-in Terminal.
pub(super) type SignInProfile = Arc<Mutex<String>>;

/// Map of open or pending-removal sign-in Terminals to their live profile slug.
pub(super) type SignInProfiles = Arc<Mutex<BTreeMap<TerminalId, SignInProfile>>>;

pub(super) fn current_sign_in_profile(profile: &SignInProfile) -> String {
    profile
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// The request that a Terminal is spawned for.
struct SpawnRequest {
    key: DedupeKey,
    now: Timestamp,
    /// Its answer once the Terminal with this id runs.
    answer: fn(TerminalId) -> ResponseBody,
    /// The Harness profile being signed in, when this Terminal is a sign-in Terminal.
    sign_in_profile: Option<SignInProfile>,
}

/// Events delivered asynchronously to the Terminals supervisor.
enum SupervisorEvent {
    /// A persisted Terminal was deleted in SQLite (for example because its Project or Thread was
    /// deleted), so its runner and PTY holders must stop.
    TerminalDeleted(TerminalId),
    /// A holder was started, or may have been, but no Terminal uses it.
    HolderAbandoned(HolderId),
    /// A sign-in Terminal of this Harness profile ended, so the profile is to be probed again.
    ReprobeProfile(String),
    /// A runner thread exited; join it to reclaim OS resources.
    RunnerExited(JoinHandle<()>),
    /// A holder-loss database write failed and must be retried while the Terminal stays intact.
    RetryHolderLoss(Box<HolderLoss>),
    /// Removing an exited Terminal failed and must be retried until storage works again.
    RetryRemoval(Box<PendingRemoval>),
    /// A holder that no Terminal uses didn't stop, and must be tried again until it ends.
    RetryHolderStop(Box<PendingRetry<Holder>>),
    /// Steady is shutting down.
    Stop,
}

/// Notifies the Terminals supervisor of database commits that deleted persisted Terminals.
#[derive(Clone)]
pub struct Notifier(Sender<SupervisorEvent>);

impl Notifier {
    /// Tells the Terminals supervisor that `terminal_id` was deleted in SQLite. Never blocks.
    pub fn terminal_deleted(&self, terminal_id: &TerminalId) {
        let _ = self
            .0
            .send(SupervisorEvent::TerminalDeleted(terminal_id.clone()));
    }
}

/// Receiving end paired with [`Notifier`], passed to [`TerminalsRuntime::recover`].
pub struct Notifications(Receiver<SupervisorEvent>);

/// Creates a [`Notifier`] / [`Notifications`] pair for wiring database commits to Terminals.
pub fn notifier() -> (Notifier, Notifications) {
    let (tx, rx) = mpsc::channel();
    (Notifier(tx), Notifications(rx))
}

/// What Steady has of a Terminal.
enum TerminalEntry {
    /// It has a holder, whether or not its program has ended.
    Live(RunnerHandle),
    /// It has ended, and its holder is gone.
    EndedWithoutHolder(ParkedViews),
    /// Its holder is being started, for the first time or by a Restart.
    Starting(ParkedViews),
    /// Steady can't speak to its holder.
    Incompatible,
}

/// Per-connection outer palette and input-recency tracking for the whole Environment.
#[derive(Default)]
struct PaletteTracker {
    clients: BTreeMap<ConnectionId, ClientPaletteState>,
    active: Option<Palette>,
    next_seq: u64,
}

#[derive(Default)]
struct ClientPaletteState {
    palette: Option<Palette>,
    palette_seq: u64,
    /// The last `view_activity.last_input` this client reported, on its own clock. A later one
    /// means that there was new input.
    view_activity_last_input: Option<Timestamp>,
    /// When its user's last input was, and a number that tells inputs at the same time apart.
    /// The time is on Steady's clock, but for input from before the client's first report, which
    /// only the client's clock can tell.
    input_activity: Option<(Timestamp, u64)>,
}

impl PaletteTracker {
    fn set_palette(&mut self, conn: ConnectionId, palette: Palette) -> Option<Palette> {
        self.next_seq += 1;
        let seq = self.next_seq;
        let entry = self.clients.entry(conn).or_default();
        entry.palette = Some(palette);
        entry.palette_seq = seq;
        self.recompute()
    }

    fn note_input(&mut self, conn: ConnectionId, at: Timestamp) -> Option<Palette> {
        self.next_seq += 1;
        let seq = self.next_seq;
        let entry = self.clients.entry(conn).or_default();
        let candidate = (at, seq);
        if entry
            .input_activity
            .is_none_or(|existing| candidate >= existing)
        {
            entry.input_activity = Some(candidate);
        }
        self.recompute()
    }

    fn note_view_activity(
        &mut self,
        conn: ConnectionId,
        client_last_input: Timestamp,
        steady_now: Timestamp,
    ) -> Option<Palette> {
        let entry = self.clients.entry(conn).or_default();
        let advanced = entry
            .view_activity_last_input
            .is_none_or(|prev| client_last_input > prev);
        if !advanced {
            return None;
        }
        let is_first = entry
            .view_activity_last_input
            .replace(client_last_input)
            .is_none();
        // The first report may be of input long before the client connected.
        let at = if is_first {
            client_last_input.min(steady_now)
        } else {
            steady_now
        };
        self.note_input(conn, at)
    }

    fn current(&self) -> Option<Palette> {
        self.active.clone()
    }

    /// Picks the palette of the connected client with the most recent input (falling back to the
    /// most recently registered palette when no client has reported input yet). Returns
    /// `Some(palette)` only when the winning palette actually changed.
    fn recompute(&mut self) -> Option<Palette> {
        let winner = self
            .clients
            .values()
            .filter_map(|client| {
                let palette = client.palette.as_ref()?;
                Some((client.input_activity, client.palette_seq, palette))
            })
            .max_by_key(|(input_activity, palette_seq, _)| (*input_activity, *palette_seq))
            .map(|(_, _, palette)| palette.clone());
        match winner {
            Some(next) if self.active.as_ref() != Some(&next) => {
                self.active = Some(next.clone());
                Some(next)
            }
            _ => None,
        }
    }
}

struct Inner {
    context: Arc<Context>,
    events: Sender<SupervisorEvent>,
    entries: Mutex<BTreeMap<TerminalId, TerminalEntry>>,
    palettes: Mutex<PaletteTracker>,
    starting: Mutex<HashSet<TerminalId>>,
    start_done: Condvar,
    /// Mutating Terminal requests currently running on background threads, serialized per
    /// [`DedupeKey`] so a re-sent request waits for the first attempt's dedupe outcome instead of
    /// spawning or closing twice.
    in_flight_requests: Mutex<HashSet<DedupeKey>>,
    request_done: Condvar,
    /// Holders currently being stopped by a background cleanup thread, so concurrent cleanups
    /// never fight over a holder's single Steady connection.
    ending_holders: Mutex<HashSet<HolderId>>,
    /// Runner threads spawned while Steady runs, joined when their runner ends or on shutdown.
    runner_threads: Mutex<BTreeMap<u64, JoinHandle<()>>>,
    next_runner_id: Mutex<u64>,
    /// Open or pending-removal sign-in Terminals mapped to their shared profile slug, so
    /// `SettingsEdit::RenameProfile` updates them synchronously under the SQLite write lock.
    sign_in_profiles: SignInProfiles,
    /// Sign-in profile slugs allocated in [`Terminals::sign_in`] before their `TerminalId` is
    /// registered in `sign_in_profiles`, closing the rename window during launch setup.
    starting_sign_ins: Mutex<Vec<Weak<Mutex<String>>>>,
    /// Set once Steady shuts down, so that it doesn't wait for a re-probe.
    stopping: AtomicBool,
}

struct SignInRegistration<'a> {
    profiles: &'a SignInProfiles,
    terminal_id: Option<TerminalId>,
}

impl<'a> SignInRegistration<'a> {
    fn register(
        profiles: &'a SignInProfiles,
        terminal_id: TerminalId,
        profile: SignInProfile,
    ) -> Self {
        profiles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(terminal_id.clone(), profile);
        Self {
            profiles,
            terminal_id: Some(terminal_id),
        }
    }

    fn disarm(&mut self) {
        self.terminal_id = None;
    }
}

impl Drop for SignInRegistration<'_> {
    fn drop(&mut self) {
        if let Some(terminal_id) = self.terminal_id.take() {
            self.profiles
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&terminal_id);
        }
    }
}

struct InFlightRequest<'a> {
    inner: &'a Inner,
    key: DedupeKey,
}

impl Drop for InFlightRequest<'_> {
    fn drop(&mut self) {
        self.inner
            .in_flight_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
        self.inner.request_done.notify_all();
    }
}

struct HolderCleanup<'a> {
    inner: &'a Inner,
    holder_id: HolderId,
}

impl Drop for HolderCleanup<'_> {
    fn drop(&mut self) {
        self.inner
            .ending_holders
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.holder_id);
    }
}

impl Inner {
    fn begin_request(&self, key: DedupeKey) -> InFlightRequest<'_> {
        let in_flight = self
            .in_flight_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut in_flight = self
            .request_done
            .wait_while(in_flight, |set| set.contains(&key))
            .unwrap_or_else(PoisonError::into_inner);
        in_flight.insert(key);
        InFlightRequest { inner: self, key }
    }

    fn wait_while_starting(&self, terminal_id: &TerminalId) {
        let starting = self.starting.lock().unwrap_or_else(PoisonError::into_inner);
        let _starting = self
            .start_done
            .wait_while(starting, |set| set.contains(terminal_id))
            .unwrap_or_else(PoisonError::into_inner);
    }

    fn begin_holder_cleanup(&self, holder_id: HolderId) -> Option<HolderCleanup<'_>> {
        let mut ending = self
            .ending_holders
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if ending.insert(holder_id.clone()) {
            Some(HolderCleanup {
                inner: self,
                holder_id,
            })
        } else {
            None
        }
    }

    fn entries(&self) -> MutexGuard<'_, BTreeMap<TerminalId, TerminalEntry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn palettes(&self) -> MutexGuard<'_, PaletteTracker> {
        self.palettes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn runner_threads(&self) -> MutexGuard<'_, BTreeMap<u64, JoinHandle<()>>> {
        self.runner_threads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends `command` to every runner.
    fn send_to_all(&self, mut command: impl FnMut() -> RunnerCommand) {
        for entry in self.entries().values() {
            if let TerminalEntry::Live(handle) = entry {
                handle.send(command());
            }
        }
    }

    fn push_palette_to_all(&self, palette: Palette) {
        self.send_to_all(|| RunnerCommand::SetPalette(Box::new(palette.clone())));
    }

    /// Starts a runner for a Terminal, which takes over the Views of one that is starting.
    fn register_runner(
        self: &Arc<Self>,
        terminal_id: TerminalId,
        init_builder: impl FnOnce(Vec<AttachedView>, OnFinish) -> RunnerInit,
    ) -> io::Result<()> {
        let runner_id = {
            let mut next = self
                .next_runner_id
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *next += 1;
            *next
        };
        let inner = Arc::clone(self);
        let id = terminal_id.clone();
        let on_finish: OnFinish =
            Box::new(move |outcome, inbox| inner.runner_finished(runner_id, id, outcome, inbox));
        // Held, so that the runner gets the newest palette and then every later one.
        let palettes = self.palettes();
        // Held, so that the runner can't end before it is registered.
        let mut entries = self.entries();
        let views = match entries.remove(&terminal_id) {
            Some(TerminalEntry::Starting(parked)) => parked.into_views(),
            _ => Vec::new(),
        };
        let (handle, thread) = spawn_runner(runner_id, init_builder(views, on_finish))?;
        if let Some(palette) = palettes.current() {
            handle.send(RunnerCommand::SetPalette(Box::new(palette)));
        }
        entries.insert(terminal_id, TerminalEntry::Live(handle));
        self.runner_threads().insert(runner_id, thread);
        Ok(())
    }

    /// Puts what a runner left in its place, unless something else is there already.
    fn runner_finished(
        &self,
        runner_id: u64,
        terminal_id: TerminalId,
        outcome: RunnerOutcome,
        inbox: &Receiver<RunnerEvent>,
    ) {
        let mut entries = self.entries();
        let is_current = matches!(
            entries.get(&terminal_id),
            Some(TerminalEntry::Live(handle)) if handle.id() == runner_id
        );
        let mut retry_loss = None;
        let mut retry_removal = None;
        if is_current {
            match outcome {
                RunnerOutcome::Parked {
                    mut views,
                    restart,
                    pending_loss,
                } => {
                    for event in inbox.try_iter() {
                        if let RunnerEvent::Command(command) = event {
                            views.apply(command);
                        }
                    }
                    if let Some(restart) = restart {
                        entries.insert(terminal_id, TerminalEntry::Starting(views));
                        let _ = restart.send(Ok(()));
                    } else {
                        entries.insert(terminal_id, TerminalEntry::EndedWithoutHolder(views));
                    }
                    retry_loss = pending_loss;
                }
                RunnerOutcome::Unreachable => {
                    for event in inbox.try_iter() {
                        if let RunnerEvent::Command(RunnerCommand::Attach { reply, .. }) = event {
                            let _ = reply.send(Err(not_attachable()));
                        }
                    }
                    entries.insert(terminal_id, TerminalEntry::Incompatible);
                }
                RunnerOutcome::Removed => {
                    entries.remove(&terminal_id);
                }
                RunnerOutcome::RemovalPending(removal) => {
                    entries.remove(&terminal_id);
                    retry_removal = Some(removal);
                }
            }
        }
        drop(entries);
        if let Some(loss) = retry_loss {
            let _ = self.events.send(SupervisorEvent::RetryHolderLoss(loss));
        }
        if let Some(removal) = retry_removal {
            let _ = self.events.send(SupervisorEvent::RetryRemoval(removal));
        }
        if let Some(thread) = self.runner_threads().remove(&runner_id) {
            let _ = self.events.send(SupervisorEvent::RunnerExited(thread));
        }
    }
}

/// Shared handle to Steady's Terminals manager, used by client sessions and Steady features.
#[derive(Clone)]
pub struct Terminals {
    inner: Arc<Inner>,
}

/// Owns the Terminals supervisor background thread. Dropping it stops all Terminal runners and
/// waits for them to join before the database closes, leaving non-ephemeral PTY holders running.
pub struct TerminalsRuntime {
    inner: Arc<Inner>,
    supervisor: Option<JoinHandle<()>>,
}

impl TerminalsRuntime {
    /// Recovers persisted non-ephemeral Terminals and their PTY holders on Steady startup,
    /// cleans up stale ephemeral index records and orphaned deleted-Terminal holders, and starts
    /// the background supervisor thread.
    pub fn recover(
        context: Context,
        notifier: &Notifier,
        notifications: Notifications,
    ) -> io::Result<(Self, Arc<Terminals>)> {
        let context = Arc::new(context);
        let inner = Arc::new(Inner {
            context: Arc::clone(&context),
            events: notifier.0.clone(),
            entries: Mutex::new(BTreeMap::new()),
            palettes: Mutex::new(PaletteTracker::default()),
            starting: Mutex::new(HashSet::new()),
            start_done: Condvar::new(),
            in_flight_requests: Mutex::new(HashSet::new()),
            request_done: Condvar::new(),
            ending_holders: Mutex::new(HashSet::new()),
            runner_threads: Mutex::new(BTreeMap::new()),
            next_runner_id: Mutex::new(0),
            sign_in_profiles: Arc::new(Mutex::new(BTreeMap::new())),
            starting_sign_ins: Mutex::new(Vec::new()),
            stopping: AtomicBool::new(false),
        });

        // Clean up any leftover ephemeral Terminal records from before a crash, and invalidate
        // any Harness profile whose sign-in Terminal was still open when Steady crashed.
        let now = (context.clock)();
        context
            .database
            .write(move |tx| {
                db_terminals::delete_stale_index_records(tx, now)?;
                crate::database::model_lists::invalidate_active_sign_ins(tx)
            })
            .map_err(io::Error::other)?;

        let (stored_terminals, abandoned) = context
            .database
            .read(|connection| {
                Ok((
                    db_terminals::all(connection)?,
                    holders::abandoned_by_terminals(connection)?,
                ))
            })
            .map_err(io::Error::other)?;

        let mut active_input_files = HashSet::new();
        for stored in stored_terminals {
            recover_one_terminal(&inner, stored, &mut active_input_files)?;
        }
        sweep_stale_input_files(&context.paths.terminal_inputs(), &active_input_files);

        let supervisor_inner = Arc::clone(&inner);
        let supervisor = thread::Builder::new()
            .name("steady-terminals".to_owned())
            .spawn(move || run_supervisor(supervisor_inner, notifications.0, abandoned))?;

        let terminals = Arc::new(Terminals {
            inner: Arc::clone(&inner),
        });
        Ok((
            Self {
                inner,
                supervisor: Some(supervisor),
            },
            terminals,
        ))
    }
}

impl Drop for TerminalsRuntime {
    fn drop(&mut self) {
        self.inner.stopping.store(true, Ordering::Relaxed);
        self.inner.send_to_all(|| RunnerCommand::Stop);
        let threads: Vec<JoinHandle<()>> = std::mem::take(&mut *self.inner.runner_threads())
            .into_values()
            .collect();
        for thread in threads {
            let _ = thread.join();
        }
        let _ = self.inner.events.send(SupervisorEvent::Stop);
        if let Some(supervisor) = self.supervisor.take() {
            let _ = supervisor.join();
        }
    }
}

struct PendingRetry<T> {
    item: T,
    next_attempt: Instant,
    backoff: Duration,
}

impl<T> PendingRetry<T> {
    fn new(item: T, now: Instant) -> Self {
        Self {
            item,
            next_attempt: now + END_RETRY_INITIAL,
            backoff: END_RETRY_INITIAL,
        }
    }

    fn schedule_next(&mut self, now: Instant) {
        self.backoff = (self.backoff * 2).min(END_RETRY_MAX);
        self.next_attempt = now + self.backoff;
    }
}

fn next_retry_wait(
    losses: &BTreeMap<TerminalId, PendingRetry<HolderLoss>>,
    removals: &BTreeMap<TerminalId, PendingRetry<PendingRemoval>>,
    stops: &BTreeMap<HolderId, PendingRetry<Holder>>,
    now: Instant,
) -> Option<Duration> {
    losses
        .values()
        .map(|entry| entry.next_attempt)
        .chain(removals.values().map(|entry| entry.next_attempt))
        .chain(stops.values().map(|entry| entry.next_attempt))
        .map(|due| due.saturating_duration_since(now))
        .min()
}

fn retry_due_losses(inner: &Inner, pending: &mut BTreeMap<TerminalId, PendingRetry<HolderLoss>>) {
    let now = Instant::now();
    let due_ids: Vec<TerminalId> = pending
        .iter()
        .filter(|(_, entry)| entry.next_attempt <= now)
        .map(|(id, _)| id.clone())
        .collect();
    for terminal_id in due_ids {
        if inner.stopping.load(Ordering::Relaxed) {
            return;
        }
        let Some(entry) = pending.get(&terminal_id) else {
            continue;
        };
        let loss = entry.item.clone();
        let holder_id = loss.holder_id.clone();
        let clock_now = (inner.context.clock)();
        match inner
            .context
            .database
            .write(move |tx| persist_holder_loss(tx, &loss, clock_now))
        {
            Ok(applied) => {
                pending.remove(&terminal_id);
                if applied {
                    tracing::debug!(
                        %terminal_id,
                        %holder_id,
                        "recorded Terminal holder loss on retry"
                    );
                } else {
                    tracing::debug!(
                        %terminal_id,
                        %holder_id,
                        "dropped pending Terminal holder loss for deleted or restarted Terminal"
                    );
                }
            }
            Err(error) => {
                if let Some(entry) = pending.get_mut(&terminal_id) {
                    tracing::warn!(
                        %terminal_id,
                        %holder_id,
                        %error,
                        "cannot store Terminal holder loss; retrying"
                    );
                    entry.schedule_next(Instant::now());
                }
            }
        }
    }
}

fn retry_due_removals(
    inner: &Arc<Inner>,
    cleanups: &mut Vec<JoinHandle<()>>,
    pending: &mut BTreeMap<TerminalId, PendingRetry<PendingRemoval>>,
) {
    let now = Instant::now();
    let due_ids: Vec<TerminalId> = pending
        .iter()
        .filter(|(_, entry)| entry.next_attempt <= now)
        .map(|(id, _)| id.clone())
        .collect();
    for terminal_id in due_ids {
        if inner.stopping.load(Ordering::Relaxed) {
            return;
        }
        let Some(entry) = pending.get(&terminal_id) else {
            continue;
        };
        let record = entry.item.record.clone();
        let holder_id = entry.item.holder_id.clone();
        let sign_in_profiles = Arc::clone(&inner.sign_in_profiles);
        let clock_now = (inner.context.clock)();
        let write_holder_id = holder_id.clone();
        let tid = terminal_id.clone();
        match inner.context.database.write(move |tx| {
            let applied = remove_terminal_if_present(tx, &record, &write_holder_id, clock_now)?;
            if applied
                && let Some(profile) = sign_in_profiles
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&tid)
                    .cloned()
            {
                let slug = current_sign_in_profile(&profile);
                crate::database::model_lists::sign_in_ended(tx, &slug)?;
            }
            Ok(applied)
        }) {
            Ok(applied) => {
                inner
                    .sign_in_profiles
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&terminal_id);
                let Some(entry) = pending.remove(&terminal_id) else {
                    continue;
                };
                if applied {
                    tracing::debug!(
                        %terminal_id,
                        %holder_id,
                        "removed exited Terminal on retry"
                    );
                    if !inner.stopping.load(Ordering::Relaxed) {
                        let removal = entry.item;
                        spawn_cleanup(inner, cleanups, move |inner| {
                            finish_removed_holder(inner, removal);
                        });
                    }
                } else {
                    tracing::debug!(
                        %terminal_id,
                        %holder_id,
                        "dropped pending Terminal removal for already removed Terminal"
                    );
                }
            }
            Err(error) => {
                if let Some(entry) = pending.get_mut(&terminal_id) {
                    tracing::warn!(
                        %terminal_id,
                        %holder_id,
                        %error,
                        "cannot remove a Terminal; retrying"
                    );
                    entry.schedule_next(Instant::now());
                }
            }
        }
    }
}

/// Tries again to end the holders that are due, each on its own cleanup thread.
fn retry_due_stops(
    inner: &Arc<Inner>,
    cleanups: &mut Vec<JoinHandle<()>>,
    pending: &mut BTreeMap<HolderId, PendingRetry<Holder>>,
) {
    if inner.stopping.load(Ordering::Relaxed) {
        return;
    }
    let now = Instant::now();
    let due_ids: Vec<HolderId> = pending
        .iter()
        .filter(|(_, entry)| entry.next_attempt <= now)
        .map(|(id, _)| id.clone())
        .collect();
    for holder_id in due_ids {
        let Some(mut retry) = pending.remove(&holder_id) else {
            continue;
        };
        spawn_cleanup(inner, cleanups, move |inner| {
            if let Some(holder) = end_unused_holder(inner, retry.item) {
                retry.item = holder;
                retry.schedule_next(Instant::now());
                let _ = inner
                    .events
                    .send(SupervisorEvent::RetryHolderStop(Box::new(retry)));
            }
        });
    }
}

fn finish_removed_holder(inner: &Inner, removal: PendingRemoval) {
    let PendingRemoval {
        holder_id,
        holder_paths,
        exit_seq,
        holder_gone,
        ..
    } = removal;
    let Some(_cleaning) = inner.begin_holder_cleanup(holder_id.clone()) else {
        return;
    };
    let ended = holder_gone
        || match stop_pty_holder_socket(&holder_paths, exit_seq) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(%holder_id, %error, "cannot stop a removed Terminal's holder");
                false
            }
        };
    if !ended {
        return;
    }
    remove_holder_files(&holder_paths);
    let delete_id = holder_id.clone();
    if let Err(error) = inner
        .context
        .database
        .write(move |tx| holders::delete(tx, &delete_id))
    {
        tracing::warn!(%holder_id, %error, "cannot forget an ended Terminal holder");
    }
}

fn run_supervisor(inner: Arc<Inner>, inbox: Receiver<SupervisorEvent>, abandoned: Vec<Holder>) {
    let mut cleanups: Vec<JoinHandle<()>> = Vec::new();
    let mut pending_losses: BTreeMap<TerminalId, PendingRetry<HolderLoss>> = BTreeMap::new();
    let mut pending_removals: BTreeMap<TerminalId, PendingRetry<PendingRemoval>> = BTreeMap::new();
    let mut pending_stops: BTreeMap<HolderId, PendingRetry<Holder>> = BTreeMap::new();
    spawn_cleanup(&inner, &mut cleanups, move |inner| {
        end_holders(inner, abandoned);
    });
    loop {
        // Nothing is retried once Steady is stopping, so a due retry mustn't keep this spinning.
        let wait = if inner.stopping.load(Ordering::Relaxed) {
            None
        } else {
            next_retry_wait(
                &pending_losses,
                &pending_removals,
                &pending_stops,
                Instant::now(),
            )
        };
        let event = match wait {
            Some(wait) => match inbox.recv_timeout(wait) {
                Ok(event) => Some(event),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            },
            None => match inbox.recv() {
                Ok(event) => Some(event),
                Err(_) => break,
            },
        };
        match event {
            Some(SupervisorEvent::TerminalDeleted(terminal_id)) => {
                pending_losses.remove(&terminal_id);
                pending_removals.remove(&terminal_id);
                spawn_cleanup(&inner, &mut cleanups, move |inner| {
                    clean_up_deleted(inner, &terminal_id);
                });
            }
            Some(SupervisorEvent::HolderAbandoned(holder_id)) => {
                spawn_cleanup(&inner, &mut cleanups, move |inner| {
                    let holder = inner
                        .context
                        .database
                        .read(|connection| holders::get(connection, &holder_id));
                    match holder {
                        Ok(holder) => end_holders(inner, holder),
                        Err(error) => {
                            tracing::error!(%holder_id, %error, "cannot load an abandoned holder");
                        }
                    }
                });
            }
            Some(SupervisorEvent::ReprobeProfile(slug)) => {
                spawn_cleanup(&inner, &mut cleanups, move |inner| {
                    let is_stopping = || inner.stopping.load(Ordering::Relaxed);
                    let Context {
                        profiles, upgrader, ..
                    } = &*inner.context;
                    harness_list::reprobe(profiles, upgrader, &slug, &is_stopping);
                });
            }
            Some(SupervisorEvent::RunnerExited(thread)) => {
                let _ = thread.join();
            }
            Some(SupervisorEvent::RetryHolderLoss(loss)) => {
                pending_losses.insert(
                    loss.stored.id.clone(),
                    PendingRetry::new(*loss, Instant::now()),
                );
            }
            Some(SupervisorEvent::RetryRemoval(removal)) => {
                pending_removals.insert(
                    removal.record.id.clone(),
                    PendingRetry::new(*removal, Instant::now()),
                );
            }
            Some(SupervisorEvent::RetryHolderStop(retry)) => {
                pending_stops.insert(retry.item.id.clone(), *retry);
            }
            Some(SupervisorEvent::Stop) => break,
            None => {}
        }
        retry_due_losses(&inner, &mut pending_losses);
        retry_due_removals(&inner, &mut cleanups, &mut pending_removals);
        retry_due_stops(&inner, &mut cleanups, &mut pending_stops);
    }
    for cleanup in cleanups {
        let _ = cleanup.join();
    }
}

/// Runs `cleanup` on its own thread, because a holder may take seconds to end.
fn spawn_cleanup(
    inner: &Arc<Inner>,
    cleanups: &mut Vec<JoinHandle<()>>,
    cleanup: impl FnOnce(&Inner) + Send + 'static,
) {
    cleanups.retain(|thread| !thread.is_finished());
    let inner = Arc::clone(inner);
    let thread = thread::Builder::new()
        .name("steady-pty-cleanup".to_owned())
        .spawn(move || cleanup(&inner));
    match thread {
        Ok(thread) => cleanups.push(thread),
        Err(error) => tracing::error!(%error, "cannot start a Terminal cleanup"),
    }
}

/// Ends the runner and the holders of a Terminal that was deleted.
fn clean_up_deleted(inner: &Inner, terminal_id: &TerminalId) {
    inner.wait_while_starting(terminal_id);
    let entry = inner.entries().remove(terminal_id);
    if let Some(TerminalEntry::Live(handle)) = entry {
        let (tx, rx) = mpsc::sync_channel(1);
        if handle.send(RunnerCommand::Close {
            reason: TerminalEndReason::Closed,
            closer: Some(Closer {
                request: None,
                done: tx,
            }),
        }) {
            let _ = rx.recv();
        }
    }
    remove_input_files_for_terminal(&inner.context.paths.terminal_inputs(), terminal_id);
    let holders = inner
        .context
        .database
        .read(|connection| holders::of_terminal(connection, terminal_id));
    match holders {
        Ok(holders) => end_holders(inner, holders),
        Err(error) => {
            tracing::error!(%terminal_id, %error, "cannot load deleted Terminal's holders");
        }
    }
}

/// Ends holders that no Terminal uses, and forgets those that ended. The supervisor tries again
/// those that didn't stop, unless they rejected Steady.
fn end_holders(inner: &Inner, holders: impl IntoIterator<Item = Holder>) {
    for holder in holders {
        if let Some(holder) = end_unused_holder(inner, holder) {
            let retry = PendingRetry::new(holder, Instant::now());
            let _ = inner
                .events
                .send(SupervisorEvent::RetryHolderStop(Box::new(retry)));
        }
    }
}

/// Ends a holder that no Terminal uses, and forgets it. Returns it if it's to be tried again.
fn end_unused_holder(inner: &Inner, holder: Holder) -> Option<Holder> {
    // Another cleanup may be ending it already.
    let _cleaning = inner.begin_holder_cleanup(holder.id.clone())?;
    let holder = match inner
        .context
        .database
        .read(|connection| holders::get(connection, &holder.id))
    {
        Ok(Some(fresh)) => fresh,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(holder_id = %holder.id, %error, "cannot check unused Terminal holder");
            holder
        }
    };
    if let Err(error) = stop_pty_holder(&holder) {
        tracing::warn!(holder_id = %holder.id, %error, "cannot stop an unused Terminal holder");
        // During M2, this leaves an incompatible one running. A Steady that can speak to it ends
        // it.
        return (!matches!(error, ClientError::Rejected { .. })).then_some(holder);
    }
    let deleted = inner
        .context
        .database
        .write(move |tx| holders::delete(tx, &holder.id));
    if let Err(error) = deleted {
        tracing::warn!(%error, "cannot forget an ended Terminal holder");
    }
    None
}

fn recover_one_terminal(
    inner: &Arc<Inner>,
    mut stored: StoredTerminal,
    active_input_files: &mut HashSet<PathBuf>,
) -> io::Result<()> {
    let now = (inner.context.clock)();
    let holder = match &stored.holder_id {
        Some(holder_id) => inner
            .context
            .database
            .read(|connection| holders::get(connection, holder_id))
            .map_err(io::Error::other)?,
        None => None,
    };
    let Some(holder) = holder else {
        return mark_ended_without_holder(inner, stored, None, now);
    };

    if holder.state == HolderState::Lost {
        return mark_ended_without_holder(inner, stored, None, now);
    }

    let grace = match holder.state {
        HolderState::Spawning => SPAWN_GRACE,
        _ => Duration::ZERO,
    };
    match connect_with_grace(&holder.paths.socket, grace) {
        Ok(client) if client.protocol_version() == PROTOCOL_VERSION => {
            let version = client.protocol_version();
            // A Steady that couldn't speak to the holder left it `Incompatible`, whatever it was
            // before. Its exit was stored together with how the Terminal ended.
            let already_exited = holder.state == HolderState::Exited
                || matches!(
                    stored.state,
                    TerminalState::Ended {
                        reason: TerminalEndReason::Exited { .. }
                            | TerminalEndReason::Signaled { .. }
                    }
                );
            if already_exited {
                if let Some(path) = stored.input_file.take() {
                    remove_file_if_present(&path);
                }
            } else if let Some(path) = &stored.input_file {
                active_input_files.insert(path.clone());
            }
            let holder_id = holder.id.clone();
            // Another version of Steady may not have been able to speak to it.
            stored.attachable = true;
            let stored_clone = stored.clone();
            inner
                .context
                .database
                .write(move |tx| {
                    holders::answered(tx, &holder_id, version)?;
                    if already_exited {
                        holders::ended(tx, &holder_id, HolderState::Exited)?;
                    }
                    db_terminals::update_live(tx, &stored_clone, now)?;
                    Ok(())
                })
                .map_err(io::Error::other)?;

            let terminal_id = stored.id.clone();
            let record = stored.to_record();
            let input_file = stored.input_file.clone();
            let exit_seq = already_exited.then_some(holder.cursor);
            let acked_cursor = if already_exited {
                holder.cursor.saturating_sub(1)
            } else {
                holder.cursor
            };
            inner.register_runner(terminal_id, |_views, on_finish| RunnerInit {
                context: Arc::clone(&inner.context),
                client,
                holder_id: holder.id,
                holder_paths: holder.paths,
                acked_cursor,
                exit_seq,
                record,
                stored: Some(stored),
                input_file,
                initial_views: Vec::new(),
                detached_since: None,
                sign_in_profiles: Arc::clone(&inner.sign_in_profiles),
                on_ended: None,
                on_finish,
            })?;
        }
        Ok(client) => {
            // Connected, but protocol version differs during M2: leave holder running and mark
            // not attachable.
            let version = client.protocol_version();
            client.close();
            mark_incompatible(
                inner,
                stored,
                &holder.id,
                Some(version),
                now,
                active_input_files,
            )?;
        }
        Err(ClientError::Rejected {
            protocol_version,
            reason,
        }) => {
            tracing::warn!(
                terminal_id = %stored.id,
                holder_id = %holder.id,
                protocol_version,
                %reason,
                "leaving incompatible Terminal holder running (marked not attachable)"
            );
            mark_incompatible(
                inner,
                stored,
                &holder.id,
                Some(protocol_version),
                now,
                active_input_files,
            )?;
        }
        Err(error) if is_gone(&error) => {
            tracing::info!(
                terminal_id = %stored.id,
                holder_id = %holder.id,
                %error,
                "recovered Terminal holder is gone"
            );
            mark_ended_without_holder(inner, stored, Some(&holder), now)?;
        }
        Err(error) => {
            // Unexpected protocol error on handshake during M2: treat as incompatible and leave
            // the holder running rather than killing a user's live Terminal.
            tracing::warn!(
                terminal_id = %stored.id,
                holder_id = %holder.id,
                %error,
                "cannot speak to Terminal holder; leaving it running as not attachable"
            );
            mark_incompatible(inner, stored, &holder.id, None, now, active_input_files)?;
        }
    }
    Ok(())
}

fn mark_ended_without_holder(
    inner: &Arc<Inner>,
    mut stored: StoredTerminal,
    lost_holder: Option<&Holder>,
    now: Timestamp,
) -> io::Result<()> {
    if let Some(path) = stored.input_file.take() {
        remove_file_if_present(&path);
    }
    if matches!(stored.state, TerminalState::Running) {
        stored.state = TerminalState::Ended {
            reason: TerminalEndReason::HolderLost,
        };
    }
    stored.attachable = true;
    let lost_id = lost_holder.map(|holder| holder.id.clone());
    let stored_clone = stored.clone();
    inner
        .context
        .database
        .write(move |tx| {
            if let Some(holder_id) = &lost_id {
                holders::ended(tx, holder_id, HolderState::Lost)?;
            }
            db_terminals::update_live(tx, &stored_clone, now)?;
            Ok(())
        })
        .map_err(io::Error::other)?;
    if let Some(holder) = lost_holder {
        remove_holder_files(&holder.paths);
    }
    inner.entries().insert(
        stored.id.clone(),
        TerminalEntry::EndedWithoutHolder(ParkedViews::new(stored.size, Vec::new())),
    );
    Ok(())
}

fn mark_incompatible(
    inner: &Arc<Inner>,
    mut stored: StoredTerminal,
    holder_id: &HolderId,
    protocol_version: Option<u32>,
    now: Timestamp,
    active_input_files: &mut HashSet<PathBuf>,
) -> io::Result<()> {
    if matches!(stored.state, TerminalState::Running) {
        if let Some(path) = &stored.input_file {
            active_input_files.insert(path.clone());
        }
    } else if let Some(path) = stored.input_file.take() {
        remove_file_if_present(&path);
    }
    stored.attachable = false;
    let holder_id = holder_id.clone();
    let stored_clone = stored.clone();
    inner
        .context
        .database
        .write(move |tx| {
            holders::incompatible(tx, &holder_id, protocol_version)?;
            db_terminals::update_live(tx, &stored_clone, now)?;
            Ok(())
        })
        .map_err(io::Error::other)?;
    inner
        .entries()
        .insert(stored.id.clone(), TerminalEntry::Incompatible);
    Ok(())
}

impl Terminals {
    /// Spawns a Worktree setup command as a non-ephemeral Terminal and, if a Thread is named, opens
    /// it as a new Tab in that Thread's Open items layout atomically.
    pub fn spawn_worktree_setup(
        &self,
        request: SpawnWorktreeSetup,
    ) -> Result<TerminalRecord, RequestError> {
        let placement = request
            .thread_id
            .is_some()
            .then(|| TerminalPlacement::worktree_setup(request.tab_name));
        let worktree_id = request.worktree_id;
        let request = SpawnTerminal {
            project_id: Some(request.project_id),
            thread_id: request.thread_id,
            cwd: request.cwd,
            kind: TerminalKind::Command,
            command: TerminalCommand::ShellCommand {
                command: request.command,
            },
            ephemeral: false,
            on_exit: request.on_exit,
            size: request.size,
            placement,
            on_ended: request.on_ended,
        };
        self.spawn_for(request, worktree_id)
    }

    /// Updates every starting, open, or pending-removal sign-in Terminal tracking `from` to track
    /// `to`. Must be called inside the SQLite write transaction that renames `model_lists` so a
    /// concurrent Terminal start or exit cannot target the old slug after the row has moved.
    pub fn rename_sign_in_profile(&self, from: &str, to: &str) {
        if from == to {
            return;
        }
        let rename = |profile: &SignInProfile| {
            let mut slug = profile.lock().unwrap_or_else(PoisonError::into_inner);
            if slug.as_str() == from {
                *slug = to.to_owned();
            }
        };
        {
            let map = self
                .inner
                .sign_in_profiles
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for profile in map.values() {
                rename(profile);
            }
        }
        let mut starting = self
            .inner
            .starting_sign_ins
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        starting.retain(|weak| match weak.upgrade() {
            Some(profile) => {
                rename(&profile);
                true
            }
            None => false,
        });
    }

    /// Handles `RequestBody::ProfileSignIn` with mutating request deduplication: starts the TUI of
    /// the profile's Harness in an ephemeral Terminal, outside any Project or Thread and never in
    /// Open items. When the TUI exits or after 10 minutes with no View attached (whichever comes
    /// first), Steady ends the Terminal and asks the Harness for its version again.
    pub fn sign_in(
        &self,
        key: DedupeKey,
        profile: String,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        let _holding_off = self.inner.context.upgrader.hold_off();
        let _in_flight = self.inner.begin_request(key);
        if let Some(recorded) = self
            .inner
            .context
            .database
            .write(move |tx| dedupe::current(tx, &key, now))?
        {
            return Ok(recorded);
        }
        let sign_in_profile: SignInProfile = Arc::new(Mutex::new(profile.clone()));
        {
            let mut starting = self
                .inner
                .starting_sign_ins
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            starting.retain(|weak| weak.strong_count() > 0);
            starting.push(Arc::downgrade(&sign_in_profile));
        }
        let launch = match harnesses::sign_in(&self.inner.context.profiles.current(), &profile) {
            Ok(launch) => launch,
            Err(error) => return self.record_outcome(key, now, Outcome::Error(error)),
        };
        let events = self.inner.events.clone();
        let reprobe_profile = Arc::clone(&sign_in_profile);
        let request = SpawnTerminal {
            project_id: None,
            thread_id: None,
            cwd: launch.cwd,
            kind: TerminalKind::SignIn,
            command: TerminalCommand::Exec {
                program: launch.binary,
                args: launch.args,
                env_remove: launch.env_remove,
                env: launch.env,
            },
            ephemeral: true,
            on_exit: TerminalOnExit::Close,
            size: None,
            placement: None,
            on_ended: Some(Box::new(move |_| {
                let slug = current_sign_in_profile(&reprobe_profile);
                let _ = events.send(SupervisorEvent::ReprobeProfile(slug));
            })),
        };
        let answer = |terminal_id| ResponseBody::ProfileSignInStarted { terminal_id };
        self.spawn_for_request(
            request,
            None,
            SpawnRequest {
                key,
                now,
                answer,
                sign_in_profile: Some(sign_in_profile),
            },
        )
    }

    /// Handles `RequestBody::TerminalOpen` with mutating request deduplication, `cwd` defaults
    /// (Thread directory/Worktree, else Project root, else `$HOME`), optional mode-`0600` `{file}`
    /// input file writing and cleanup, and atomic Open items layout placement.
    pub fn open(
        &self,
        key: DedupeKey,
        request: TerminalOpen,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        let _holding_off = self.inner.context.upgrader.hold_off();
        let _in_flight = self.inner.begin_request(key);
        if let Some(recorded) = self
            .inner
            .context
            .database
            .write(move |tx| dedupe::current(tx, &key, now))?
        {
            return Ok(recorded);
        }
        let (spawn_req, input_file) = match prepare_open(&self.inner.context, request)? {
            Ok(prepared) => prepared,
            // A Worktree that was to be made again is left to the next Steady, and so is the client.
            Err(error) if self.inner.context.worktrees.requests().is_stopping() => {
                return Ok(Outcome::Error(error));
            }
            Err(error) => return self.record_outcome(key, now, Outcome::Error(error)),
        };
        let answer = |terminal_id| ResponseBody::TerminalOpened { terminal_id };
        self.spawn_for_request(
            spawn_req,
            input_file,
            SpawnRequest {
                key,
                now,
                answer,
                sign_in_profile: None,
            },
        )
    }

    /// Spawns the Terminal that `for_request` asks for, and answers it.
    fn spawn_for_request(
        &self,
        request: SpawnTerminal,
        input_file: Option<TerminalInputFile>,
        for_request: SpawnRequest,
    ) -> rusqlite::Result<Outcome> {
        let answer = for_request.answer;
        let spawned = self.spawn_inner(request, input_file, Some(for_request), None)?;
        Ok(match spawned {
            Ok(record) => Outcome::Result(answer(record.id)),
            Err(error) => Outcome::Error(error),
        })
    }

    /// Handles `RequestBody::TerminalClose` with mutating request deduplication.
    pub fn close_request(
        &self,
        key: DedupeKey,
        terminal_id: &TerminalId,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        let _holding_off = self.inner.context.upgrader.hold_off();
        let _in_flight = self.inner.begin_request(key);
        if let Some(recorded) = self
            .inner
            .context
            .database
            .write(move |tx| dedupe::current(tx, &key, now))?
        {
            return Ok(recorded);
        }
        let closed = self.close_and_answer(terminal_id, Some((key, now)))?;
        Ok(close_outcome(closed))
    }

    /// Spawns a new Terminal (persisted non-ephemeral or in-memory ephemeral) backed by a real
    /// PTY `steady hold` holder. When `request.placement` is set, the Terminal row, Open items
    /// entry, and Thread layout update commit atomically in one transaction.
    pub fn spawn(&self, request: SpawnTerminal) -> Result<TerminalRecord, RequestError> {
        self.spawn_for(request, None)
    }

    /// Does what [`Self::spawn`] does. The Terminal sets up the Worktree `worktree_id`, if one is
    /// named.
    fn spawn_for(
        &self,
        request: SpawnTerminal,
        worktree_id: Option<i64>,
    ) -> Result<TerminalRecord, RequestError> {
        validate_spawn(&self.inner.context.database, &request)?;
        let _holding_off = self.inner.context.upgrader.hold_off();
        self.spawn_inner(request, None, None, worktree_id)
            .map_err(|error| spawn_failed(format!("cannot record spawned Terminal: {error}")))?
    }

    /// Shared implementation for [`Self::spawn`] and the requests. When `for_request` is `Some`,
    /// every error or success outcome is recorded under that key atomically with the database
    /// commit.
    fn spawn_inner(
        &self,
        mut request: SpawnTerminal,
        input_file: Option<TerminalInputFile>,
        mut for_request: Option<SpawnRequest>,
        worktree_id: Option<i64>,
    ) -> rusqlite::Result<Result<TerminalRecord, RequestError>> {
        let sign_in_profile = for_request
            .as_mut()
            .and_then(|req| req.sign_in_profile.take());
        let dedupe = for_request
            .as_ref()
            .map(|request| (request.key, request.now));
        let now = dedupe.map_or_else(|| (self.inner.context.clock)(), |(_, ts)| ts);
        let record_err =
            |error: RequestError| -> rusqlite::Result<Result<TerminalRecord, RequestError>> {
                if let Some((key, recorded_at)) = dedupe {
                    let _ = self.record_outcome(key, recorded_at, Outcome::Error(error.clone()))?;
                }
                Ok(Err(error))
            };

        let terminal_id = match random::ulid(now) {
            Ok(ulid) => TerminalId::new(ulid.to_string()),
            Err(error) => {
                return record_err(spawn_failed(format!(
                    "cannot generate Terminal id: {error}"
                )));
            }
        };
        let mut sign_in_reg = sign_in_profile.as_ref().map(|profile| {
            SignInRegistration::register(
                &self.inner.sign_in_profiles,
                terminal_id.clone(),
                Arc::clone(profile),
            )
        });
        let holder_id = match random::ulid(now).map(|u| HolderId::new(u.to_string())) {
            Ok(Ok(id)) => id,
            Ok(Err(error)) => {
                return record_err(spawn_failed(format!("invalid holder id: {error}")));
            }
            Err(error) => {
                return record_err(spawn_failed(format!("cannot generate holder id: {error}")));
            }
        };
        let paths = HolderPaths::from_dirs(
            &self.inner.context.paths.runtime,
            &self.inner.context.paths.state,
            &holder_id,
        );
        let size = request.size.unwrap_or_else(default_terminal_size);
        let launch_cwd = request.cwd.to_string_lossy().into_owned();

        let holder = spawning_holder(&holder_id, &terminal_id, &paths);
        let preflight_project = (!request.ephemeral).then(|| {
            request
                .project_id
                .clone()
                .expect("validated non-ephemeral Terminal has a Project")
        });
        let preflight_thread = request.thread_id.clone();
        let preflight_tid = terminal_id.clone();
        let preflight_placement = request.placement.clone();
        // Pre-flight Open items & placement validation before writing any input file or forking
        // the holder, and register the holder row first so a crash mid-spawn leaves an owned
        // holder for recovery to clean up. The Terminal row, Open items entry, layout edit, and
        // dedupe outcome commit only AFTER the holder spawns, so a failed spawn never publishes a
        // ghost Terminal or alters split weights.
        let preflight = self.inner.context.database.write(
            move |tx| -> rusqlite::Result<Result<(), RequestError>> {
                if let Some(thread_id) = &preflight_thread
                    && let Err(req_err) = check_thread_not_archived(tx, thread_id)?
                {
                    record_answer(tx, dedupe, &Outcome::Error(req_err.clone()))?;
                    return Ok(Err(req_err));
                }
                if let Some(project_id) = &preflight_project
                    && let Err(error) = open_items::check_terminal_open(
                        tx,
                        project_id,
                        preflight_thread.as_ref(),
                        &preflight_tid,
                        preflight_placement,
                        now,
                    )?
                {
                    let req_err = error.into_request_error();
                    record_answer(tx, dedupe, &Outcome::Error(req_err.clone()))?;
                    return Ok(Err(req_err));
                }
                holders::insert(tx, &holder)?;
                Ok(Ok(()))
            },
        )?;
        if let Err(error) = preflight {
            return Ok(Err(error));
        }

        // Settled once, because the settings can change before the holder starts, and the quoting
        // must be for the shell that runs the command.
        let shell = current_shell(&self.inner.context);

        // Write the mode-0600 `{file}` input file inside Steady's runtime directory and substitute
        // its shell-quoted path into `command` before launching the holder.
        let mut input_file_guard = match input_file {
            Some(file) => {
                match write_input_file(
                    &self.inner.context.paths.terminal_inputs(),
                    &terminal_id,
                    &file,
                ) {
                    Ok(guard) => {
                        let quoted = shell_quote(&guard.path().to_string_lossy(), &shell);
                        if let TerminalCommand::ShellCommand { command } = &mut request.command {
                            *command = command.replace("{file}", &quoted);
                        }
                        Some(guard)
                    }
                    Err(error) => {
                        self.abandon_holder(holder_id);
                        return record_err(spawn_failed(format!(
                            "cannot write Terminal input file: {error}"
                        )));
                    }
                }
            }
            None => None,
        };
        let input_file_path = input_file_guard
            .as_ref()
            .map(|guard| guard.path().to_path_buf());

        let initial_palette = self.inner.palettes().current();
        let spawn_spec = build_spawn_spec(
            self.oom_score_adj(),
            SpawnLaunch {
                shell,
                terminal_id: &terminal_id,
                project_id: request.project_id.as_ref().map(ProjectId::as_str),
                thread_id: request.thread_id.as_ref().map(ThreadId::as_str),
                cwd: &request.cwd,
                command: &request.command,
                size,
                palette: initial_palette,
            },
        );

        let record = TerminalRecord {
            id: terminal_id.clone(),
            project_id: request.project_id.clone(),
            thread_id: request.thread_id.clone(),
            kind: request.kind,
            ephemeral: request.ephemeral,
            on_exit: request.on_exit,
            title: None,
            cwd: launch_cwd.clone(),
            foreground_program: None,
            size,
            state: TerminalState::Running,
            attachable: true,
            bell_count: 0,
            output_count: 0,
        };

        let stored = (!request.ephemeral).then(|| StoredTerminal {
            id: terminal_id.clone(),
            project_id: request
                .project_id
                .clone()
                .expect("validated non-ephemeral Terminal has a Project"),
            thread_id: request.thread_id.clone(),
            kind: request.kind,
            on_exit: request.on_exit,
            launch_cwd,
            command: request.command,
            title: None,
            cwd: record.cwd.clone(),
            foreground_program: None,
            size,
            state: TerminalState::Running,
            attachable: true,
            bell_count: 0,
            output_count: 0,
            holder_id: Some(holder_id.clone()),
            input_file: input_file_path.clone(),
        });

        let holder_request = HolderSpawnRequest::new(
            &self.inner.context.steady_binary,
            holder_id.clone(),
            paths,
            spawn_spec,
        );
        let (client, spawned) = match HolderClient::spawn(&holder_request) {
            Ok(started) => started,
            Err(error) => {
                drop(input_file_guard);
                self.abandon_holder(holder_id);
                return record_err(spawn_failed(format!("cannot spawn PTY holder: {error}")));
            }
        };
        if let Some(warning) = &spawned.warning {
            tracing::warn!(%terminal_id, %holder_id, %warning, "holder fell back to setsid");
        }

        // From here on clients may learn of the Terminal from the Environment index. Any attach
        // waits until `register_runner` finishes.
        let _guard = self.begin_start(terminal_id.clone());
        self.inner.entries().insert(
            terminal_id.clone(),
            TerminalEntry::Starting(ParkedViews::new(size, Vec::new())),
        );
        let version = client.protocol_version();
        let id = holder_id.clone();
        let to_create = stored.clone();
        let placement = request.placement;
        let ephemeral = request.ephemeral.then(|| record.clone());
        let commit_thread = request.thread_id.clone();
        let commit_cwd =
            std::fs::canonicalize(&request.cwd).unwrap_or_else(|_| request.cwd.clone());
        let opened_id = terminal_id.clone();
        let commit_sign_in_profile = sign_in_profile.clone();
        let committed = self.inner.context.database.write(
            move |tx| -> rusqlite::Result<Result<(), RequestError>> {
                if let Some(worktree) = db_worktrees::containing(tx, &commit_cwd)?
                    && worktree.stage == db_worktrees::Stage::Removing
                {
                    let req_err = worktree_failed(removing_message(&worktree.path));
                    record_answer(tx, dedupe, &Outcome::Error(req_err.clone()))?;
                    return Ok(Err(req_err));
                }
                if let Some(thread_id) = &commit_thread
                    && let Err(req_err) = check_thread_not_archived(tx, thread_id)?
                {
                    record_answer(tx, dedupe, &Outcome::Error(req_err.clone()))?;
                    return Ok(Err(req_err));
                }
                match &to_create {
                    Some(stored) => {
                        let opened = open_items::open_terminal_atomically(
                            tx,
                            &stored.project_id,
                            stored.thread_id.as_ref(),
                            &stored.id,
                            placement,
                            now,
                            |tx| db_terminals::insert_and_publish(tx, stored, now),
                        )?;
                        if let Err(error) = opened {
                            let req_err = error.into_request_error();
                            record_answer(tx, dedupe, &Outcome::Error(req_err.clone()))?;
                            return Ok(Err(req_err));
                        }
                        if let Some(worktree_id) = worktree_id {
                            db_worktrees::setting_up(tx, worktree_id, &stored.id)?;
                        }
                    }
                    None => {
                        if let Some(record) = &ephemeral {
                            db_terminals::publish_record(tx, record, now)?;
                        }
                    }
                }
                if let Some(profile) = &commit_sign_in_profile {
                    let slug = current_sign_in_profile(profile);
                    crate::database::model_lists::sign_in_started(tx, &slug)?;
                }
                holders::started(tx, &id, spawned.pid)?;
                holders::answered(tx, &id, version)?;
                if let Some(SpawnRequest {
                    key, now, answer, ..
                }) = for_request
                {
                    dedupe::record(tx, &key, now, &Outcome::Result(answer(opened_id)))?;
                }
                Ok(Ok(()))
            },
        );
        if !matches!(committed, Ok(Ok(()))) {
            client.close();
            self.inner.entries().remove(&terminal_id);
            drop(input_file_guard);
            self.abandon_holder(holder_id);
            return committed.map(|refused| refused.map(|()| record));
        }
        if let Some(reg) = &mut sign_in_reg {
            reg.disarm();
        }

        let runner_input_file = input_file_guard.as_mut().and_then(InputFileGuard::disarm);
        if let Err(error) =
            self.inner
                .register_runner(terminal_id.clone(), |initial_views, on_finish| RunnerInit {
                    context: Arc::clone(&self.inner.context),
                    client,
                    holder_id: holder_id.clone(),
                    holder_paths: spawned.paths,
                    acked_cursor: 0,
                    exit_seq: None,
                    record: record.clone(),
                    stored,
                    input_file: runner_input_file.clone(),
                    initial_views,
                    detached_since: request.ephemeral.then_some(now),
                    sign_in_profiles: Arc::clone(&self.inner.sign_in_profiles),
                    on_ended: request.on_ended,
                    on_finish,
                })
        {
            if let Some(path) = &runner_input_file {
                remove_file_if_present(path);
            }
            self.inner.entries().remove(&terminal_id);
            let err = spawn_failed(format!("cannot start Terminal runner: {error}"));
            let id = terminal_id.clone();
            let err_outcome = Outcome::Error(err.clone());
            let rollback_sign_in = sign_in_profile.clone();
            let removed = self.inner.context.database.write(move |tx| {
                if !db_terminals::delete(tx, &id, now)? {
                    db_terminals::delete_index_record(tx, &id, now)?;
                }
                if let Some(profile) = &rollback_sign_in {
                    let slug = current_sign_in_profile(profile);
                    crate::database::model_lists::sign_in_ended(tx, &slug)?;
                }
                record_answer(tx, dedupe, &err_outcome)
            });
            if removed.is_ok() {
                self.inner
                    .sign_in_profiles
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&terminal_id);
            }
            self.abandon_holder(holder_id);
            return removed.map(|()| Err(err));
        }
        Ok(Ok(record))
    }

    /// Has a holder ended that no Terminal uses, which may not even have started.
    fn abandon_holder(&self, holder_id: HolderId) {
        let _ = self
            .inner
            .events
            .send(SupervisorEvent::HolderAbandoned(holder_id));
    }

    /// Explicitly closes a Terminal (ephemeral or persisted), sending `SIGHUP` then `SIGKILL`
    /// after 5 s, acknowledging its exit, and removing its persisted state and index record.
    /// Returns whether there was such a Terminal.
    pub fn close(&self, terminal_id: &TerminalId) -> rusqlite::Result<bool> {
        self.close_and_answer(terminal_id, None)
    }

    /// [`Self::close`], which also records the answer to `request` in the transaction that
    /// removes the Terminal, so that a repeat of it never finds one without the other.
    fn close_and_answer(
        &self,
        terminal_id: &TerminalId,
        request: Option<(DedupeKey, Timestamp)>,
    ) -> rusqlite::Result<bool> {
        let mut asked = false;
        loop {
            self.wait_while_starting(terminal_id);
            let mut entries = self.inner.entries();
            match entries.get(terminal_id) {
                Some(TerminalEntry::Live(handle)) => {
                    let (done, closed) = mpsc::sync_channel(1);
                    asked = handle.send(RunnerCommand::Close {
                        reason: TerminalEndReason::Closed,
                        closer: Some(Closer { request, done }),
                    });
                    if !asked {
                        entries.remove(terminal_id);
                        drop(entries);
                        return self.delete_closed(terminal_id, request, true);
                    }
                    drop(entries);
                    if closed.recv().is_ok() {
                        return Ok(true);
                    }
                    // Its holder ended first, or the database failed the runner, so what it left
                    // is still to be removed.
                }
                Some(TerminalEntry::Starting(_)) => {}
                Some(TerminalEntry::EndedWithoutHolder(_) | TerminalEntry::Incompatible) => {
                    entries.remove(terminal_id);
                    drop(entries);
                    return self.delete_closed(terminal_id, request, true);
                }
                // The database may have failed to remove one whose runner is gone.
                None => {
                    drop(entries);
                    return self.delete_closed(terminal_id, request, asked);
                }
            }
        }
    }

    /// Deletes a Terminal that has no runner, and records the answer to `request`. The supervisor
    /// then ends any holder it still has, unless Steady can't speak to it.
    ///
    /// Returns whether there was such a Terminal, which `known` says of one that is deleted
    /// already.
    fn delete_closed(
        &self,
        terminal_id: &TerminalId,
        request: Option<(DedupeKey, Timestamp)>,
        known: bool,
    ) -> rusqlite::Result<bool> {
        let now = (self.inner.context.clock)();
        let id = terminal_id.clone();
        let sign_in_profiles = Arc::clone(&self.inner.sign_in_profiles);
        let closed = self.inner.context.database.write(move |tx| {
            // An ephemeral one has only its index record.
            let stored = db_terminals::delete(tx, &id, now)?;
            let ephemeral = db_terminals::delete_ephemeral(tx, &id, now)?;
            if ephemeral
                && let Some(profile) = sign_in_profiles
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&id)
                    .cloned()
            {
                let slug = current_sign_in_profile(&profile);
                crate::database::model_lists::sign_in_ended(tx, &slug)?;
            }
            let closed = stored || ephemeral || known;
            record_answer(tx, request, &close_outcome(closed))?;
            Ok(closed)
        })?;
        if closed {
            self.inner
                .sign_in_profiles
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(terminal_id);
            remove_input_files_for_terminal(
                &self.inner.context.paths.terminal_inputs(),
                terminal_id,
            );
        }
        Ok(closed)
    }

    /// Handles `RequestBody::TerminalRestart` with mutating request deduplication.
    pub fn restart(
        &self,
        key: DedupeKey,
        terminal_id: &TerminalId,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        let _holding_off = self.inner.context.upgrader.hold_off();
        let _in_flight = self.inner.begin_request(key);
        let _guard = self.begin_start(terminal_id.clone());
        if let Some(recorded) = self
            .inner
            .context
            .database
            .write(move |tx| dedupe::current(tx, &key, now))?
        {
            return Ok(recorded);
        }

        let Some(stored) = self
            .inner
            .context
            .database
            .read(|connection| db_terminals::get(connection, terminal_id))?
        else {
            return self.record_outcome(key, now, Outcome::Error(unknown_terminal()));
        };

        if !stored.attachable {
            return self.record_outcome(key, now, Outcome::Error(not_attachable()));
        }
        if matches!(stored.state, TerminalState::Running) {
            return self.record_outcome(
                key,
                now,
                Outcome::Error(RequestError {
                    code: ErrorCode::TerminalRunning,
                    message: "the Terminal is still running".to_owned(),
                    details: None,
                }),
            );
        }

        let launch_cwd = PathBuf::from(&stored.launch_cwd);
        let worktrees = &self.inner.context.worktrees;
        if let Err(reason) = worktrees.bring_back(stored.thread_id.as_ref(), &launch_cwd) {
            let refusal = Outcome::Error(worktree_failed(reason));
            if worktrees.requests().is_stopping() {
                return Ok(refusal);
            }
            return self.record_outcome(key, now, refusal);
        }
        if !launch_cwd.is_absolute() || !launch_cwd.is_dir() {
            return self.record_outcome(
                key,
                now,
                Outcome::Error(spawn_failed(format!(
                    "launch directory `{}` no longer exists",
                    stored.launch_cwd
                ))),
            );
        }
        let canonical_launch_cwd =
            std::fs::canonicalize(&launch_cwd).unwrap_or_else(|_| launch_cwd.clone());

        if let Err(error) = self.park_for_restart(terminal_id, stored.size) {
            return self.record_outcome(key, now, Outcome::Error(error));
        }

        // Ensure any old holder row for this Terminal is cleaned up if it was still listening.
        let old_holder_id = stored.holder_id.clone();
        if let Some(old_id) = &old_holder_id
            && let Some(old_holder) = self
                .inner
                .context
                .database
                .read(|connection| holders::get(connection, old_id))?
        {
            let _ = stop_pty_holder_socket(
                &old_holder.paths,
                (old_holder.state == HolderState::Exited).then_some(old_holder.cursor),
            );
        }

        let launch_size = match self.inner.entries().get(terminal_id) {
            Some(TerminalEntry::Starting(parked)) => parked.latest_size(),
            _ => stored.size,
        };

        let new_holder_id = match random::ulid(now).map(|u| HolderId::new(u.to_string())) {
            Ok(Ok(id)) => id,
            _ => {
                return self.record_outcome(
                    key,
                    now,
                    Outcome::Error(spawn_failed("cannot generate holder id".to_owned())),
                );
            }
        };
        let new_paths = HolderPaths::from_dirs(
            &self.inner.context.paths.runtime,
            &self.inner.context.paths.state,
            &new_holder_id,
        );

        // The holder is registered before it starts, unless the Terminal was deleted meanwhile.
        let new_holder = spawning_holder(&new_holder_id, terminal_id, &new_paths);
        let tid_check = terminal_id.clone();
        let still_exists = self.inner.context.database.write(move |tx| {
            let Some(current) = db_terminals::get(tx, &tid_check)? else {
                return Ok(false);
            };
            if !current.attachable || matches!(current.state, TerminalState::Running) {
                return Ok(false);
            }
            holders::insert(tx, &new_holder)?;
            Ok(true)
        })?;
        if !still_exists {
            self.inner.entries().remove(terminal_id);
            return self.record_outcome(key, now, Outcome::Error(unknown_terminal()));
        }

        let initial_palette = self.inner.palettes().current();
        let spawn_spec = build_spawn_spec(
            self.oom_score_adj(),
            SpawnLaunch {
                shell: current_shell(&self.inner.context),
                terminal_id,
                project_id: Some(stored.project_id.as_str()),
                thread_id: stored.thread_id.as_ref().map(ThreadId::as_str),
                cwd: &launch_cwd,
                command: &stored.command,
                size: launch_size,
                palette: initial_palette,
            },
        );
        let holder_request = HolderSpawnRequest::new(
            &self.inner.context.steady_binary,
            new_holder_id.clone(),
            new_paths.clone(),
            spawn_spec,
        );
        let (client, spawned) = match HolderClient::spawn(&holder_request) {
            Ok(started) => started,
            Err(error) => {
                self.abandon_holder(new_holder_id);
                return self.record_outcome(
                    key,
                    now,
                    Outcome::Error(spawn_failed(format!("cannot restart PTY holder: {error}"))),
                );
            }
        };
        if let Some(warning) = &spawned.warning {
            tracing::warn!(
                %terminal_id,
                holder_id = %new_holder_id,
                %warning,
                "holder fell back to setsid"
            );
        }

        let protocol_version = client.protocol_version();
        let restarted = StoredTerminal {
            title: None,
            cwd: stored.launch_cwd.clone(),
            foreground_program: None,
            size: launch_size,
            state: TerminalState::Running,
            attachable: true,
            bell_count: 0,
            output_count: 0,
            holder_id: Some(new_holder_id.clone()),
            ..stored
        };

        let outcome = Outcome::Result(ResponseBody::TerminalRestarted);
        let restarted_clone = restarted.clone();
        let hid_for_tx = new_holder_id.clone();
        let old_id_for_tx = old_holder_id.clone();
        let recorded = outcome.clone();
        let updated = self.inner.context.database.write(
            move |tx| -> rusqlite::Result<Result<(), RequestError>> {
                if db_terminals::get(tx, &restarted_clone.id)?.is_none() {
                    if let Some(old_id) = &old_id_for_tx {
                        holders::delete(tx, old_id)?;
                    }
                    let req_err = unknown_terminal();
                    dedupe::record(tx, &key, now, &Outcome::Error(req_err.clone()))?;
                    return Ok(Err(req_err));
                }
                if let Some(worktree) = db_worktrees::containing(tx, &canonical_launch_cwd)?
                    && worktree.stage == db_worktrees::Stage::Removing
                {
                    let req_err = worktree_failed(removing_message(&worktree.path));
                    dedupe::record(tx, &key, now, &Outcome::Error(req_err.clone()))?;
                    return Ok(Err(req_err));
                }
                let updated = db_terminals::update_live(tx, &restarted_clone, now)?;
                if let Some(old_id) = &old_id_for_tx {
                    holders::delete(tx, old_id)?;
                }
                if !updated {
                    let req_err = unknown_terminal();
                    dedupe::record(tx, &key, now, &Outcome::Error(req_err.clone()))?;
                    return Ok(Err(req_err));
                }
                holders::started(tx, &hid_for_tx, spawned.pid)?;
                holders::answered(tx, &hid_for_tx, protocol_version)?;
                dedupe::record(tx, &key, now, &recorded)?;
                Ok(Ok(()))
            },
        )?;
        if let Err(req_err) = updated {
            // The Terminal was deleted or its Worktree began removal concurrently while spawning;
            // stop the new holder cleanly. For `WorktreeFailed`, leave `TerminalEntry::Starting`
            // intact so `Starting::drop` restores `EndedWithoutHolder` with parked views preserved.
            client.close();
            if req_err.code == ErrorCode::UnknownTerminal {
                self.inner.entries().remove(terminal_id);
            }
            self.abandon_holder(new_holder_id);
            return Ok(Outcome::Error(req_err));
        }

        let registered =
            self.inner
                .register_runner(terminal_id.clone(), |initial_views, on_finish| RunnerInit {
                    context: Arc::clone(&self.inner.context),
                    client,
                    holder_id: new_holder_id.clone(),
                    holder_paths: spawned.paths,
                    acked_cursor: 0,
                    exit_seq: None,
                    record: restarted.to_record(),
                    stored: Some(restarted.clone()),
                    input_file: None,
                    initial_views,
                    detached_since: None,
                    sign_in_profiles: Arc::clone(&self.inner.sign_in_profiles),
                    on_ended: None,
                    on_finish,
                });
        if let Err(error) = registered {
            tracing::error!(%terminal_id, %error, "cannot start restarted Terminal runner");
            let mut ended = restarted;
            ended.state = TerminalState::Ended {
                reason: TerminalEndReason::SpawnFailed {
                    message: error.to_string(),
                },
            };
            ended.holder_id = None;
            self.inner.entries().insert(
                terminal_id.clone(),
                TerminalEntry::EndedWithoutHolder(ParkedViews::new(ended.size, Vec::new())),
            );
            self.inner
                .context
                .database
                .write(move |tx| db_terminals::update_live(tx, &ended, now))?;
            self.abandon_holder(new_holder_id);
        }
        Ok(outcome)
    }

    /// Registers an ended Terminal as starting, with its Views, once its last holder is gone.
    fn park_for_restart(
        &self,
        terminal_id: &TerminalId,
        size: TerminalSize,
    ) -> Result<(), RequestError> {
        loop {
            let mut entries = self.inner.entries();
            match entries.remove(terminal_id) {
                Some(TerminalEntry::Live(handle)) => {
                    let (reply, parked) = mpsc::sync_channel(1);
                    if !handle.send(RunnerCommand::ParkForRestart { reply }) {
                        let none = ParkedViews::new(size, Vec::new());
                        entries.insert(terminal_id.clone(), TerminalEntry::Starting(none));
                        return Ok(());
                    }
                    entries.insert(terminal_id.clone(), TerminalEntry::Live(handle));
                    drop(entries);
                    if let Ok(parked) = parked.recv() {
                        return parked;
                    }
                    // Its holder ended first, and left something else here.
                }
                Some(TerminalEntry::EndedWithoutHolder(parked)) => {
                    entries.insert(terminal_id.clone(), TerminalEntry::Starting(parked));
                    return Ok(());
                }
                Some(entry @ TerminalEntry::Incompatible) => {
                    entries.insert(terminal_id.clone(), entry);
                    return Err(not_attachable());
                }
                // Only the one Restart that is under way registers it as starting.
                Some(TerminalEntry::Starting(_)) | None => return Err(unknown_terminal()),
            }
        }
    }

    /// Attaches a client View to `terminal_id`, resizing the Terminal if needed and returning the
    /// initial post-resize snapshot.
    pub fn attach(
        &self,
        sink: ViewSink,
        view: TerminalViewId,
        terminal_id: &TerminalId,
        size: TerminalSize,
    ) -> Result<TerminalSnapshot, RequestError> {
        let attached = loop {
            self.wait_while_starting(terminal_id);
            match self.inner.entries().get_mut(terminal_id) {
                Some(TerminalEntry::Live(handle)) => {
                    let (reply, attached) = mpsc::sync_channel(1);
                    handle.send(RunnerCommand::Attach {
                        sink,
                        view,
                        size,
                        reply,
                    });
                    break attached;
                }
                Some(TerminalEntry::Starting(_)) => {}
                Some(TerminalEntry::EndedWithoutHolder(parked)) => {
                    return Ok(parked.attach(sink, view, size));
                }
                Some(TerminalEntry::Incompatible) => return Err(not_attachable()),
                None => return Err(unknown_terminal()),
            }
        };
        attached.recv().unwrap_or_else(|_| Err(unknown_terminal()))
    }

    /// Updates an attached View's size and marks it as the latest activity on `terminal_id`.
    pub fn resize_view(
        &self,
        conn: ConnectionId,
        view: TerminalViewId,
        terminal_id: &TerminalId,
        size: TerminalSize,
    ) {
        match self.inner.entries().get_mut(terminal_id) {
            Some(TerminalEntry::Live(handle)) => {
                handle.send(RunnerCommand::ResizeView { conn, view, size });
            }
            Some(TerminalEntry::EndedWithoutHolder(parked) | TerminalEntry::Starting(parked)) => {
                parked.resize(conn, view, size);
            }
            Some(TerminalEntry::Incompatible) | None => {}
        }
    }

    /// Delivers interactive input bytes from an attached View, updates View sizing activity, and
    /// updates client input recency for Environment palette propagation.
    pub fn input(
        &self,
        conn: ConnectionId,
        view: TerminalViewId,
        terminal_id: &TerminalId,
        bytes: Vec<u8>,
    ) {
        self.note_client_input(conn);
        if let Some(TerminalEntry::Live(handle)) = self.inner.entries().get(terminal_id) {
            handle.send(RunnerCommand::Input { conn, view, bytes });
        }
    }

    /// Takes a fresh snapshot for a slow View and atomically re-keys it from `old_view` to
    /// `renewed` without counting as activity.
    pub fn resync_view(
        &self,
        conn: ConnectionId,
        old_view: TerminalViewId,
        renewed: TerminalViewId,
        terminal_id: &TerminalId,
    ) -> Option<TerminalSnapshot> {
        let snapshot = loop {
            self.wait_while_starting(terminal_id);
            match self.inner.entries().get_mut(terminal_id) {
                Some(TerminalEntry::Live(handle)) => {
                    let (reply, snapshot) = mpsc::sync_channel(1);
                    handle.send(RunnerCommand::ResyncView {
                        conn,
                        old_view,
                        renewed,
                        reply,
                    });
                    break snapshot;
                }
                Some(TerminalEntry::Starting(_)) => {}
                Some(TerminalEntry::EndedWithoutHolder(parked)) => {
                    return parked.resync(conn, old_view, renewed);
                }
                Some(TerminalEntry::Incompatible) | None => return None,
            }
        };
        snapshot.recv().ok().flatten()
    }

    /// Detaches one View from `terminal_id`. Never stops the Terminal.
    pub fn detach(&self, conn: ConnectionId, view: TerminalViewId, terminal_id: &TerminalId) {
        match self.inner.entries().get_mut(terminal_id) {
            Some(TerminalEntry::Live(handle)) => {
                handle.send(RunnerCommand::Detach { conn, view });
            }
            Some(TerminalEntry::EndedWithoutHolder(parked) | TerminalEntry::Starting(parked)) => {
                parked.detach(conn, view);
            }
            Some(TerminalEntry::Incompatible) | None => {}
        }
    }

    /// Waits until `terminal_id`'s runner has processed every command sent before this call.
    /// Returns `false` if the Terminal has no live runner or the runner exits before replying.
    #[cfg(feature = "test-support")]
    pub fn sync_runner(&self, terminal_id: &TerminalId) -> bool {
        let reply = {
            let entries = self.inner.entries();
            let Some(TerminalEntry::Live(handle)) = entries.get(terminal_id) else {
                return false;
            };
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            if !handle.send(RunnerCommand::Sync { reply: reply_tx }) {
                return false;
            }
            reply_rx
        };
        reply.recv().is_ok()
    }

    /// Records the outer terminal palette for `conn` and pushes it to every PTY holder if `conn`
    /// currently wins the Environment's palette selection.
    pub fn set_client_palette(
        &self,
        conn: ConnectionId,
        palette: TerminalPalette,
    ) -> Result<(), RequestError> {
        if palette.ansi.len() > 256 {
            return Err(RequestError {
                code: ErrorCode::InvalidPalette,
                message: format!(
                    "terminal_palette accepts at most 256 ANSI colours, got {}",
                    palette.ansi.len()
                ),
                details: None,
            });
        }
        let holder_palette = to_holder_palette(&palette);
        // Held while the palette is sent, so that the holders get them in order.
        let mut palettes = self.inner.palettes();
        if let Some(next) = palettes.set_palette(conn, holder_palette) {
            self.inner.push_palette_to_all(next);
        }
        Ok(())
    }

    /// Notes interactive Terminal input from `conn` on Steady's clock and pushes `conn`'s palette
    /// to every PTY holder if `conn` now has the most recent input.
    fn note_client_input(&self, conn: ConnectionId) {
        let steady_now = (self.inner.context.clock)();
        let mut palettes = self.inner.palettes();
        if let Some(next) = palettes.note_input(conn, steady_now) {
            self.inner.push_palette_to_all(next);
        }
    }

    /// Notes a `view_activity` report from `conn`, which counts as input only when the client's
    /// `last_input` is later than in its last report.
    pub fn note_view_activity(&self, conn: ConnectionId, client_last_input: Timestamp) {
        let steady_now = (self.inner.context.clock)();
        let mut palettes = self.inner.palettes();
        if let Some(next) = palettes.note_view_activity(conn, client_last_input, steady_now) {
            self.inner.push_palette_to_all(next);
        }
    }

    /// Cleans up all attached Views and palette state belonging to a closed connection.
    pub fn connection_closed(&self, conn: ConnectionId) {
        for entry in self.inner.entries().values_mut() {
            match entry {
                TerminalEntry::Live(handle) => {
                    handle.send(RunnerCommand::ConnectionClosed { conn });
                }
                TerminalEntry::EndedWithoutHolder(parked) | TerminalEntry::Starting(parked) => {
                    parked.connection_closed(conn);
                }
                TerminalEntry::Incompatible => {}
            }
        }
        // The palette in use stays, until another client has input or sends its own.
        self.inner.palettes().clients.remove(&conn);
    }

    fn wait_while_starting(&self, terminal_id: &TerminalId) {
        self.inner.wait_while_starting(terminal_id);
    }

    fn oom_score_adj(&self) -> u16 {
        self.inner
            .context
            .profiles
            .settings
            .current()
            .get::<HarnessSettings>()
            .oom_score_adj
    }

    fn record_outcome(
        &self,
        key: DedupeKey,
        now: Timestamp,
        outcome: Outcome,
    ) -> rusqlite::Result<Outcome> {
        let recorded = outcome.clone();
        self.inner
            .context
            .database
            .write(move |tx| dedupe::record(tx, &key, now, &recorded))?;
        Ok(outcome)
    }

    fn begin_start(&self, terminal_id: TerminalId) -> Starting<'_> {
        let mut starting = self
            .inner
            .starting
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        starting = self
            .inner
            .start_done
            .wait_while(starting, |set| set.contains(&terminal_id))
            .unwrap_or_else(PoisonError::into_inner);
        starting.insert(terminal_id.clone());
        Starting {
            inner: &self.inner,
            terminal_id,
        }
    }
}

struct Starting<'a> {
    inner: &'a Inner,
    terminal_id: TerminalId,
}

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        // A Restart that failed leaves the Terminal ended. A first start removes it instead.
        let mut entries = self.inner.entries();
        if let Some(TerminalEntry::Starting(_)) = entries.get(&self.terminal_id)
            && let Some(TerminalEntry::Starting(parked)) = entries.remove(&self.terminal_id)
        {
            let ended = TerminalEntry::EndedWithoutHolder(parked);
            entries.insert(self.terminal_id.clone(), ended);
        }
        drop(entries);
        self.inner
            .starting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.terminal_id);
        self.inner.start_done.notify_all();
    }
}

/// The answer to a `terminal_close`, by whether there was such a Terminal.
fn close_outcome(closed: bool) -> Outcome {
    if closed {
        Outcome::Result(ResponseBody::TerminalClosed)
    } else {
        Outcome::Error(unknown_terminal())
    }
}

/// Records the answer to the request that a Terminal is opened or closed for, if there is one.
fn record_answer(
    tx: &mut WriteTx<'_>,
    request: Option<(DedupeKey, Timestamp)>,
    outcome: &Outcome,
) -> rusqlite::Result<()> {
    match request {
        Some((key, now)) => dedupe::record(tx, &key, now, outcome),
        None => Ok(()),
    }
}

fn validate_spawn(database: &Database, request: &SpawnTerminal) -> Result<(), RequestError> {
    if !request.cwd.is_absolute() || !request.cwd.is_dir() {
        return Err(RequestError {
            code: ErrorCode::InvalidCwd,
            message: "the cwd isn't an absolute path to a directory".to_owned(),
            details: None,
        });
    }
    if request.kind == TerminalKind::SignIn && !request.ephemeral {
        return Err(spawn_failed(
            "a sign_in Terminal must be ephemeral".to_owned(),
        ));
    }
    if request.ephemeral && request.placement.is_some() {
        return Err(open::invalid_placement(
            "an ephemeral Terminal cannot be placed in Open items",
        ));
    }
    if request.placement.is_some() && request.thread_id.is_none() {
        return Err(open::invalid_placement(
            "placing a Terminal in a layout requires a Thread",
        ));
    }
    if !request.ephemeral && request.project_id.is_none() {
        return Err(RequestError {
            code: ErrorCode::UnknownProject,
            message: "a non-ephemeral Terminal must belong to a Project".to_owned(),
            details: None,
        });
    }
    if let Some(project_id) = &request.project_id {
        let exists = database
            .read(|connection| db_projects::get(connection, project_id))
            .map_err(|error| spawn_failed(format!("cannot check Project: {error}")))?
            .is_some();
        if !exists {
            return Err(RequestError {
                code: ErrorCode::UnknownProject,
                message: "there is no such Project".to_owned(),
                details: None,
            });
        }
    }
    if let Some(thread_id) = &request.thread_id {
        let thread = database
            .read(|connection| db_threads::get(connection, thread_id))
            .map_err(|error| spawn_failed(format!("cannot check Thread: {error}")))?;
        let Some(thread) = thread else {
            return Err(RequestError {
                code: ErrorCode::UnknownThread,
                message: "there is no such Thread".to_owned(),
                details: None,
            });
        };
        if (!request.ephemeral && thread.project_id.as_ref() != request.project_id.as_ref())
            || matches!(
                (&thread.project_id, &request.project_id),
                (Some(thread_project), Some(req_project)) if thread_project != req_project
            )
        {
            return Err(RequestError {
                code: ErrorCode::UnknownThread,
                message: "the Thread does not belong to this Project".to_owned(),
                details: None,
            });
        }
    }
    Ok(())
}

struct SpawnLaunch<'a> {
    shell: PathBuf,
    terminal_id: &'a TerminalId,
    project_id: Option<&'a str>,
    thread_id: Option<&'a str>,
    cwd: &'a std::path::Path,
    command: &'a TerminalCommand,
    size: TerminalSize,
    palette: Option<Palette>,
}

/// The row of a PTY holder that is about to be started.
fn spawning_holder(id: &HolderId, terminal_id: &TerminalId, paths: &HolderPaths) -> Holder {
    Holder {
        id: id.clone(),
        kind: HolderKind::Pty,
        owner: HolderOwner::Terminal(terminal_id.clone()),
        paths: paths.clone(),
        pid: None,
        protocol_version: None,
        state: HolderState::Spawning,
        cursor: 0,
    }
}

fn build_spawn_spec(oom_score_adj: u16, launch: SpawnLaunch<'_>) -> SpawnSpec {
    let shell = launch.shell;
    let (binary, args, extra_env_remove, extra_env) = match launch.command {
        TerminalCommand::Shell => (shell, Vec::new(), &[][..], BTreeMap::new()),
        TerminalCommand::ShellCommand { command } => (
            shell,
            vec!["-lc".to_owned(), command.clone()],
            &[][..],
            BTreeMap::new(),
        ),
        TerminalCommand::Exec {
            program,
            args,
            env_remove,
            env,
        } => (
            program.clone(),
            args.clone(),
            env_remove.as_slice(),
            env.clone(),
        ),
    };
    let (env_remove, env) = terminal_environment(
        launch.terminal_id,
        launch.project_id,
        launch.thread_id,
        extra_env_remove,
        &extra_env,
    );
    let mut spec = SpawnSpec::new(binary, launch.cwd)
        .args(args)
        .pty(pty_size(launch.size));
    spec.env_remove = env_remove;
    spec.env = env;
    if let Some(palette) = launch.palette {
        spec = spec.palette(palette);
    }
    if oom_score_adj > 0 {
        spec = spec.oom_score_adj(i32::from(oom_score_adj));
    }
    spec
}

/// The shell that Terminals start with the settings as they are now.
fn current_shell(context: &Context) -> PathBuf {
    let settings = context.profiles.settings.current();
    resolve_shell(
        settings.get::<TerminalSettings>(),
        &context.profiles.variables,
    )
}

fn resolve_shell(settings: &TerminalSettings, variables: &crate::profile::Variables) -> PathBuf {
    if let Some(shell) = settings
        .shell
        .as_deref()
        .filter(|shell| !shell.trim().is_empty())
    {
        return expand_home(shell, variables);
    }
    if let Some(shell) = variables("SHELL").filter(|shell| !shell.is_empty()) {
        return PathBuf::from(shell);
    }
    PathBuf::from("/bin/sh")
}

fn to_holder_palette(wire: &TerminalPalette) -> Palette {
    let rgb = |colour: TerminalRgb| Rgb {
        r: colour.r,
        g: colour.g,
        b: colour.b,
    };
    let mut palette = Palette {
        foreground: rgb(wire.foreground),
        background: rgb(wire.background),
        cursor: wire.cursor.map(rgb),
        scheme: match wire.scheme {
            TerminalColourScheme::Dark => ColourScheme::Dark,
            TerminalColourScheme::Light => ColourScheme::Light,
        },
        ..Palette::default()
    };
    for (slot, colour) in palette.colours.iter_mut().zip(&wire.ansi) {
        *slot = rgb(*colour);
    }
    palette
}

fn unknown_terminal() -> RequestError {
    RequestError {
        code: ErrorCode::UnknownTerminal,
        message: "there is no such Terminal".to_owned(),
        details: None,
    }
}

fn not_attachable() -> RequestError {
    RequestError {
        code: ErrorCode::TerminalNotAttachable,
        message: "this Terminal's holder speaks an incompatible protocol version".to_owned(),
        details: None,
    }
}

/// Refusal message returned when attempting to open or spawn a Terminal on an archived Thread.
pub(crate) const ARCHIVED_THREAD_REFUSAL: &str = "cannot open a Terminal on an archived Thread";

fn check_thread_not_archived(
    connection: &rusqlite::Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Result<(), RequestError>> {
    match db_threads::metadata(connection, thread_id)? {
        None => Ok(Err(RequestError {
            code: ErrorCode::UnknownThread,
            message: "there is no such Thread".to_owned(),
            details: None,
        })),
        Some(meta) if meta.archived_at.is_some() => {
            Ok(Err(spawn_failed(ARCHIVED_THREAD_REFUSAL.to_owned())))
        }
        Some(_) => Ok(Ok(())),
    }
}

fn spawn_failed(message: String) -> RequestError {
    RequestError {
        code: ErrorCode::TerminalSpawnFailed,
        message,
        details: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_retry_backs_off_from_initial_to_max() {
        let start = Instant::now();
        let mut retry = PendingRetry::new((), start);
        assert_eq!(retry.backoff, END_RETRY_INITIAL);
        assert_eq!(retry.next_attempt, start + END_RETRY_INITIAL);

        let mut expected = END_RETRY_INITIAL;
        let mut now = start;
        while expected < END_RETRY_MAX {
            expected = (expected * 2).min(END_RETRY_MAX);
            now += Duration::from_millis(1);
            retry.schedule_next(now);
            assert_eq!(retry.backoff, expected);
            assert_eq!(retry.next_attempt, now + expected);
        }

        // Stays capped at END_RETRY_MAX on further failures.
        now += Duration::from_millis(1);
        retry.schedule_next(now);
        assert_eq!(retry.backoff, END_RETRY_MAX);
        assert_eq!(retry.next_attempt, now + END_RETRY_MAX);
    }

    #[test]
    fn build_spawn_spec_propagates_exec_env_remove_and_leaves_shells_alone() {
        let terminal_id = TerminalId::new("term-1");
        let cwd = PathBuf::from("/repo");
        let exec = TerminalCommand::Exec {
            program: PathBuf::from("pi"),
            args: vec!["--login".to_owned()],
            env_remove: vec![
                "PI_CODING_AGENT_DIR".to_owned(),
                "TMUX".to_owned(),
                "TERM_PROGRAM".to_owned(),
                "STEAD_TERMINAL".to_owned(),
            ],
            env: BTreeMap::from([("CUSTOM".to_owned(), "yes".to_owned())]),
        };
        let spec = build_spawn_spec(
            0,
            SpawnLaunch {
                shell: PathBuf::from("/bin/sh"),
                terminal_id: &terminal_id,
                project_id: Some("proj-1"),
                thread_id: None,
                cwd: &cwd,
                command: &exec,
                size: TerminalSize {
                    columns: std::num::NonZeroU16::new(80).unwrap(),
                    rows: std::num::NonZeroU16::new(24).unwrap(),
                },
                palette: None,
            },
        );
        assert_eq!(
            spec.env_remove
                .iter()
                .filter(|key| key.as_str() == "PI_CODING_AGENT_DIR")
                .count(),
            1
        );
        assert_eq!(
            spec.env_remove
                .iter()
                .filter(|key| key.as_str() == "TMUX")
                .count(),
            1
        );
        assert_eq!(
            spec.env.get("TERM_PROGRAM").map(String::as_str),
            Some("stead")
        );
        assert_eq!(
            spec.env.get("STEAD_TERMINAL").map(String::as_str),
            Some("term-1")
        );
        assert_eq!(
            spec.env.get("STEAD_PROJECT").map(String::as_str),
            Some("proj-1")
        );
        assert_eq!(spec.env.get("CUSTOM").map(String::as_str), Some("yes"));

        for command in [
            TerminalCommand::Shell,
            TerminalCommand::ShellCommand {
                command: "echo hi".to_owned(),
            },
        ] {
            let shell_spec = build_spawn_spec(
                0,
                SpawnLaunch {
                    shell: PathBuf::from("/bin/sh"),
                    terminal_id: &terminal_id,
                    project_id: None,
                    thread_id: None,
                    cwd: &cwd,
                    command: &command,
                    size: TerminalSize {
                        columns: std::num::NonZeroU16::new(80).unwrap(),
                        rows: std::num::NonZeroU16::new(24).unwrap(),
                    },
                    palette: None,
                },
            );
            assert!(
                !shell_spec
                    .env_remove
                    .iter()
                    .any(|k| k == "PI_CODING_AGENT_DIR")
            );
        }
    }
}
