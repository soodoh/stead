//! `keep_awake`: while a Turn runs, or a Thread has Background work, Steady has the system keep the
//! machine awake, through `caffeinate` on macOS and `systemd-inhibit` elsewhere. It is on by
//! default on macOS only.
//!
//! The program that does it is a child of Steady's, which ends with Steady however Steady ends:
//! `caffeinate` watches Steady's pid, and `systemd-inhibit` runs a `cat` of a pipe that only
//! Steady holds. An [upgrade](crate::upgrade) keeps the pid, so it ends the child first, through
//! the [`Lease`].

use std::io;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::database::{Database, threads};
use crate::profile::{Variables, find_on_path};
use crate::settings::sections::KeepAwake;
use crate::settings::watch::LiveSettings;
use crate::upgrade::Upgrader;

/// How often it looks again without being told of a change, such as for a child that ended.
const RECHECK: Duration = Duration::from_secs(5);
/// How long after the program couldn't be started, or ended by itself, it is tried again. It does
/// that at once where the system has no inhibitor to take, such as in a container.
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// The program that keeps the machine awake, while one does. It outlives one Steady in the process.
#[derive(Default)]
pub struct Lease(Mutex<Held>);

#[derive(Default)]
struct Held {
    child: Option<Child>,
    /// When the program couldn't be started, or ended by itself.
    failed_at: Option<Instant>,
}

/// Keeps the machine from being kept awake until it is dropped.
pub struct Suspended<'a> {
    _held: MutexGuard<'a, Held>,
}

impl Lease {
    /// Lets the machine sleep, and keeps it that way while the guard is held.
    pub fn suspend(&self) -> Suspended<'_> {
        let mut held = self.held();
        held.release();
        Suspended { _held: held }
    }

    fn hold(&self, start: impl FnOnce() -> io::Result<Child>) {
        self.held().hold(start);
    }

    fn release(&self) {
        self.held().release();
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Held {
    fn hold(&mut self, start: impl FnOnce() -> io::Result<Child>) {
        if let Some(child) = &mut self.child {
            match child.try_wait() {
                Ok(Some(status)) => {
                    tracing::warn!(%status, "the program that keeps the machine awake ended");
                    self.child = None;
                    self.failed_at = Some(Instant::now());
                }
                _ => return,
            }
        }
        if self.failed_at.is_some_and(|at| at.elapsed() < RETRY_AFTER) {
            return;
        }
        match start() {
            Ok(child) => {
                self.child = Some(child);
                self.failed_at = None;
            }
            Err(error) => {
                tracing::warn!(%error, "cannot keep the machine awake");
                self.failed_at = Some(Instant::now());
            }
        }
    }

    fn release(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        // The `cat` under `systemd-inhibit` ends when this closes.
        drop(child.stdin.take());
        // It fails only when the child has been waited for, which only this does.
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Tells the monitor that a Thread or a setting may have changed. It never blocks.
#[derive(Clone)]
pub struct Notifier {
    wake: SyncSender<()>,
}

impl Notifier {
    /// Has the monitor look again.
    pub fn changed(&self) {
        // One wake-up that is already waiting covers this change too.
        let _ = self.wake.try_send(());
    }
}

/// What the monitor hears of from its [`Notifier`].
pub struct Notifications(Receiver<()>);

/// A [`Notifier`] and what it tells.
pub fn notifier() -> (Notifier, Notifications) {
    let (wake, woken) = mpsc::sync_channel(1);
    (Notifier { wake }, Notifications(woken))
}

/// What the monitor works with.
pub struct Context {
    /// The database.
    pub database: Arc<Database>,
    /// The settings, which have `keep_awake`.
    pub settings: LiveSettings,
    /// Holds the [`Lease`], and is held off while the program is started.
    pub upgrader: Arc<Upgrader>,
    /// Where the program is looked for.
    pub variables: Variables,
}

/// Keeps the machine awake while there is a reason to. Dropping it lets the machine sleep.
pub struct Monitor {
    stopping: Arc<AtomicBool>,
    notifier: Notifier,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    /// Starts watching the Threads and the settings.
    pub fn start(
        context: Context,
        notifier: &Notifier,
        notifications: Notifications,
    ) -> io::Result<Self> {
        let stopping = Arc::new(AtomicBool::new(false));
        let thread = thread::Builder::new()
            .name("steady-keep-awake".to_owned())
            .spawn({
                let stopping = Arc::clone(&stopping);
                move || run(&context, &notifications, &stopping)
            })?;
        Ok(Self {
            stopping,
            notifier: notifier.clone(),
            thread: Some(thread),
        })
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.notifier.changed();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(context: &Context, Notifications(woken): &Notifications, stopping: &AtomicBool) {
    while !stopping.load(Ordering::SeqCst) {
        reconcile(context);
        if let Err(RecvTimeoutError::Disconnected) = woken.recv_timeout(RECHECK) {
            break;
        }
    }
    context.upgrader.awake().release();
}

fn reconcile(context: &Context) {
    let enabled = context
        .settings
        .current()
        .get::<KeepAwake>()
        .keep_awake
        .unwrap_or(cfg!(target_os = "macos"));
    let wanted = enabled
        && context
            .database
            .read(threads::is_agent_working)
            .unwrap_or_else(|error| {
                tracing::error!(%error, "cannot tell whether an agent is working");
                false
            });
    if !wanted {
        context.upgrader.awake().release();
        return;
    }
    // An upgrade would hand a child that is being started the descriptors.
    let _starting = context.upgrader.hold_off();
    context.upgrader.awake().hold(|| start(&context.variables));
}

/// Starts the program that keeps the machine awake until it is ended.
fn start(variables: &Variables) -> io::Result<Child> {
    let name = if cfg!(target_os = "macos") {
        "caffeinate"
    } else {
        "systemd-inhibit"
    };
    let program = variables("PATH")
        .and_then(|path| find_on_path(name, &path))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("`{name}` isn't on Steady's PATH"),
            )
        })?;
    let mut command = Command::new(program);
    if cfg!(target_os = "macos") {
        command
            .args(["-i", "-w", &std::process::id().to_string()])
            .stdin(Stdio::null());
    } else {
        command
            .args([
                "--what=idle:sleep",
                "--who=Steady",
                "--why=An agent is working",
                "--mode=block",
                "cat",
            ])
            .stdin(Stdio::piped());
    }
    command.stdout(Stdio::null()).stderr(Stdio::null()).spawn()
}
