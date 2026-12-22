//! The running Harnesses: one runner per Thread whose Harness has a process, started by the
//! first command for it and gone when the process ends.
//!
//! Steady is crash-only, so a runner keeps nothing it can't read back from the database:
//!
//! - `launch` starts a process in a holder, which the registry has before the holder exists;
//! - `runner` moves records from the holder and commands to it;
//! - `ingest` is the transaction that commits what a batch of both changed.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};

use stead_harness::HeadlessLaunchRequest;
use stead_harness::launch::HeadlessSession;
use stead_protocol::thread_log::ThreadId;

use crate::connections::Clock;
use crate::database::{Database, holders, outbox};
use crate::paths::Paths;
use crate::upgrade::Upgrader;

mod ingest;
mod launch;
mod runner;

use runner::Runner;

/// How a Harness profile launches a session in a directory.
pub type LaunchProfile =
    Arc<dyn Fn(PathBuf, HeadlessSession) -> HeadlessLaunchRequest + Send + Sync>;

/// What every runner works with.
pub struct Context {
    /// The database.
    pub database: Arc<Database>,
    /// Tells the time.
    pub clock: Clock,
    /// Where the holders' sockets and spools go.
    pub paths: Paths,
    /// The `steady` that runs as each holder.
    pub steady_binary: PathBuf,
    /// The Harness profile every Thread runs under.
    pub launch_profile: LaunchProfile,
    /// Upgrades Steady, but not while a holder is starting.
    pub upgrader: Arc<Upgrader>,
}

/// What the supervisor is told.
enum Event {
    /// A Thread's Harness was sent a command.
    CommandAccepted(ThreadId),
    /// A Thread's runner is done.
    RunnerEnded(ThreadId),
    /// Steady is stopping.
    Stop,
}

/// Where the commits say which Threads' Harnesses were sent commands.
#[derive(Clone)]
pub struct Notifier(Sender<Event>);

impl Notifier {
    /// Says that this Thread's outbox has a new command. It never blocks.
    pub fn command_accepted(&self, thread_id: &ThreadId) {
        // It fails only when Steady is stopping, and then the command waits for the next one.
        let _ = self.0.send(Event::CommandAccepted(thread_id.clone()));
    }
}

/// The [`Notifier`]'s other end, for [`Harnesses::start`].
pub struct Notifications(Receiver<Event>);

/// A notifier, which the database needs before the Harnesses can have the database.
pub fn notifier() -> (Notifier, Notifications) {
    let (events, inbox) = mpsc::channel();
    (Notifier(events), Notifications(inbox))
}

/// Runs the Harnesses until it is dropped. That leaves their holders running, for the next
/// Steady.
pub struct Harnesses {
    events: Sender<Event>,
    supervisor: Option<JoinHandle<()>>,
}

impl Harnesses {
    /// Starts a runner for every Thread that already has something in its outbox, and for
    /// every one that `notifications` names from now on.
    pub fn start(
        context: Context,
        notifier: &Notifier,
        notifications: Notifications,
    ) -> io::Result<Self> {
        let events = notifier.0.clone();
        let mut supervisor = Supervisor {
            context: Arc::new(context),
            events: events.clone(),
            runners: BTreeMap::new(),
        };
        let supervisor = thread::Builder::new()
            .name("steady-harnesses".to_owned())
            .spawn(move || supervisor.run(&notifications.0))?;
        Ok(Self {
            events,
            supervisor: Some(supervisor),
        })
    }
}

impl Drop for Harnesses {
    fn drop(&mut self) {
        let _ = self.events.send(Event::Stop);
        if let Some(supervisor) = self.supervisor.take() {
            let _ = supervisor.join();
        }
    }
}

/// Keeps at most one runner per Thread.
struct Supervisor {
    context: Arc<Context>,
    events: Sender<Event>,
    runners: BTreeMap<ThreadId, RunnerHandle>,
}

struct RunnerHandle {
    control: runner::Control,
    thread: JoinHandle<()>,
}

impl Supervisor {
    fn run(&mut self, inbox: &Receiver<Event>) {
        if let Err(error) = self.pick_up() {
            tracing::error!(%error, "cannot pick up what the last Steady left");
        }
        while let Ok(event) = inbox.recv() {
            match event {
                Event::CommandAccepted(thread_id) => match self.runners.get(&thread_id) {
                    // One that is about to end leaves the command for `runner_ended`.
                    Some(runner) => runner.control.nudge(),
                    None => self.start_runner(thread_id),
                },
                Event::RunnerEnded(thread_id) => self.runner_ended(thread_id),
                Event::Stop => break,
            }
        }
        for runner in self.runners.values() {
            runner.control.stop();
        }
        for runner in std::mem::take(&mut self.runners).into_values() {
            let _ = runner.thread.join();
        }
    }

    /// Finishes what the last Steady committed to and may not have got to.
    fn pick_up(&mut self) -> rusqlite::Result<()> {
        let (exited, waiting) = self
            .context
            .database
            .read(|connection| Ok((holders::exited(connection)?, outbox::threads(connection)?)))?;
        for holder in exited {
            // A holder takes its socket along once its exit is acknowledged.
            if holder.paths.socket.exists()
                && let Err(error) = runner::acknowledge_exit(&holder.paths.socket, holder.cursor)
            {
                tracing::warn!(holder_id = %holder.id, %error, "cannot end a holder");
            }
        }
        for thread_id in waiting {
            self.start_runner(thread_id);
        }
        Ok(())
    }

    fn start_runner(&mut self, thread_id: ThreadId) {
        let (runner, control) = Runner::new(Arc::clone(&self.context), thread_id.clone());
        let ended = Ended {
            events: self.events.clone(),
            thread_id: thread_id.clone(),
        };
        let thread = thread::Builder::new()
            .name("steady-runner".to_owned())
            .spawn(move || {
                let _ended = ended;
                runner.run();
            });
        match thread {
            Ok(thread) => {
                self.runners
                    .insert(thread_id, RunnerHandle { control, thread });
            }
            Err(error) => tracing::error!(%thread_id, %error, "cannot start a Harness's runner"),
        }
    }

    /// Starts the next runner for a Thread that was sent a command its last one didn't see.
    fn runner_ended(&mut self, thread_id: ThreadId) {
        let Some(runner) = self.runners.remove(&thread_id) else {
            return;
        };
        if runner.thread.join().is_err() {
            // Starting it again now could panic forever. The Thread's next command does.
            tracing::error!(%thread_id, "a Harness's runner panicked");
            return;
        }
        let waiting = self
            .context
            .database
            .read(|connection| outbox::accepted(connection, &thread_id));
        match waiting {
            Ok(commands) if commands.is_empty() => {}
            Ok(_) => self.start_runner(thread_id),
            Err(error) => tracing::error!(%thread_id, %error, "cannot read a Thread's outbox"),
        }
    }
}

/// Says that a runner has ended when it is dropped, however the runner ended.
struct Ended {
    events: Sender<Event>,
    thread_id: ThreadId,
}

impl Drop for Ended {
    fn drop(&mut self) {
        let _ = self.events.send(Event::RunnerEnded(self.thread_id.clone()));
    }
}
