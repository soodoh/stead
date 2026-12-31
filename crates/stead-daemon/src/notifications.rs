//! Tells the user what happened while they weren't looking.
//!
//! - A transaction that does something notable [notes](crate::database::WriteTx::notify) a
//!   [`NotificationFact`], which goes out once it commits. [`turns`] holds back the end of a Turn
//!   while more is to come of it.
//! - The [`Monitor`] looks up what a fact is about, and has [`decision`] say what to show and what to
//!   take away, given the settings and what the user [looks at](crate::view_activity).
//! - Each [`Sink`] carries that out in its own way, such as [`freedesktop`] on a Linux
//!   desktop or [`macos`] through `Stead Notifier.app` on macOS.
//! - A click goes through [`clicks`] to the client that the user used last.
//!
//! Which notifications show is only in memory. After a restart, one from before stays until the user
//! or the desktop removes it: a notification server that has restarted too gives its ids out anew, so
//! taking it away by its id could hit another program's.

use std::io;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rusqlite::Connection;
use stead_protocol::Timestamp;
use stead_protocol::notification::NotificationObject;
use stead_protocol::request::ViewedObject;
use stead_protocol::thread::RunId;
use stead_protocol::thread_log::{ThreadId, TurnId};

use crate::connections::Clock;
use crate::database::{Database, thread_log, threads, turn_ends, workflows};
use crate::needs_you::{self, Item, Owner};
use crate::settings::sections::{NotificationKind, Notifications as Switches};
use crate::settings::watch::LiveSettings;
use crate::view_activity::ViewActivityTracker;

pub mod clicks;
pub mod decision;
#[cfg(target_os = "linux")]
pub mod freedesktop;
pub mod macos;
pub mod sink;
pub mod turns;

use decision::{Action, Audience, Decisions, Event, Situation};
use sink::{BackendStatus, Sink};

/// How often the monitor re-reads Steady's clock while a Turn's end waits.
const TICK: Duration = Duration::from_millis(50);

/// A notable fact that Steady's notification pipeline acts on.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum NotificationFact {
    /// Something waits for the user.
    NeedsYouCreated {
        /// The Needs you item.
        item: Box<Item>,
    },
    /// A Needs you item no longer waits, whoever resolved it.
    NeedsYouResolved {
        /// The item's id.
        id: String,
    },
    /// A Thread's Turn finished, and nothing more is to come of it by itself.
    TurnFinished {
        /// The Thread.
        thread_id: ThreadId,
        /// The Turn.
        turn_id: TurnId,
        /// What still runs in the background.
        still_running: StillRunning,
        /// When it was known to be finished.
        at: Timestamp,
    },
    /// A Thread's Turn failed, or its scheduled usage-limit resume ran out of retries.
    ThreadFailed {
        /// The Thread that failed.
        thread_id: ThreadId,
        /// Why it failed, when known.
        reason: Option<String>,
        /// When it failed.
        at: Timestamp,
    },
    /// A Thread that was scheduled to resume at its usage-limit reset successfully resumed.
    ResumedAtReset {
        /// The Thread that resumed.
        thread_id: ThreadId,
        /// When the resume succeeded.
        at: Timestamp,
    },
    /// A Run failed.
    RunFailed {
        /// The Run.
        run_id: RunId,
        /// Why it failed, when known.
        reason: Option<String>,
        /// When it failed.
        at: Timestamp,
    },
    /// A Run finished.
    RunFinished {
        /// The Run.
        run_id: RunId,
        /// How it finished, when there is more to say.
        reason: Option<String>,
        /// When it finished.
        at: Timestamp,
    },
}

/// What a Thread still runs in the background when its Turn has finished.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StillRunning {
    /// How many commands.
    pub commands: usize,
    /// How many monitors.
    pub monitors: usize,
}

/// Hears each [`NotificationFact`] after the transaction that produced it commits.
pub type FactListener = Arc<dyn Fn(NotificationFact) + Send + Sync>;

/// The default [`FactListener`], which logs the facts.
pub fn log_facts() -> FactListener {
    Arc::new(|fact| match fact {
        NotificationFact::NeedsYouCreated { item } => {
            tracing::info!(
                fact = "needs_you_created",
                id = item.id,
                kind = item.kind.as_str(),
                "notification fact emitted"
            );
        }
        NotificationFact::TurnFinished {
            thread_id,
            turn_id,
            at,
            ..
        } => {
            tracing::info!(
                fact = "turn_finished",
                %thread_id,
                %turn_id,
                %at,
                "notification fact emitted"
            );
        }
        NotificationFact::ThreadFailed {
            thread_id,
            reason,
            at,
        } => {
            tracing::info!(
                fact = "thread_failed",
                %thread_id,
                reason = reason.as_deref().unwrap_or(""),
                %at,
                "notification fact emitted"
            );
        }
        NotificationFact::ResumedAtReset { thread_id, at } => {
            tracing::info!(
                fact = "resumed_at_reset",
                %thread_id,
                %at,
                "notification fact emitted"
            );
        }
        NotificationFact::RunFailed { run_id, reason, at } => {
            tracing::info!(
                fact = "run_failed",
                %run_id,
                reason = reason.as_deref().unwrap_or(""),
                %at,
                "notification fact emitted"
            );
        }
        NotificationFact::RunFinished { run_id, at, .. } => {
            tracing::info!(fact = "run_finished", %run_id, %at, "notification fact emitted");
        }
        NotificationFact::NeedsYouResolved { .. } => {}
    })
}

/// What wakes the [`Monitor`].
enum Wake {
    Fact(NotificationFact),
    /// This Thread was deleted.
    Deleted(ThreadId),
    /// The user turned to a View of this.
    Looked(ViewedObject),
    /// A Thread changed, which can release the end of a Turn.
    Changed,
    Stop,
}

/// Tells the [`Monitor`] what happened.
#[derive(Clone)]
pub struct Notifier(Sender<Wake>);

impl Notifier {
    /// A fact was committed. Never blocks.
    pub fn fact(&self, fact: NotificationFact) {
        let _ = self.0.send(Wake::Fact(fact));
    }

    /// A Thread was deleted. Never blocks.
    pub fn thread_deleted(&self, thread_id: &ThreadId) {
        let _ = self.0.send(Wake::Deleted(thread_id.clone()));
    }

    /// The Environment index changed, as it does whenever a Thread does. Never blocks.
    pub fn index_changed(&self) {
        let _ = self.0.send(Wake::Changed);
    }
}

/// What the [`Notifier`] wakes. Taken by [`Monitor::start`].
pub struct Notifications(Receiver<Wake>);

/// Creates a [`Notifier`] / [`Notifications`] pair.
pub fn notifier() -> (Notifier, Notifications) {
    let (sender, receiver) = mpsc::channel();
    (Notifier(sender), Notifications(receiver))
}

/// What the [`Monitor`] works with.
pub struct Context {
    /// The database.
    pub database: Arc<Database>,
    /// Tells the time.
    pub clock: Clock,
    /// The settings, with a switch for each kind.
    pub settings: LiveSettings,
    /// What the user looks at.
    pub view_activity: Arc<ViewActivityTracker>,
    /// Where notifications go.
    pub sinks: Arc<[Box<dyn Sink>]>,
}

/// The thread that notifies the user.
pub struct Monitor {
    wake: Sender<Wake>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    /// Starts it, with the facts from before, and with the ends of Turns that still wait.
    pub fn start(
        context: Context,
        notifier: &Notifier,
        notifications: Notifications,
    ) -> io::Result<Self> {
        let wake = notifier.0.clone();
        context.view_activity.on_look({
            let wake = wake.clone();
            move |object| {
                let _ = wake.send(Wake::Looked(object.clone()));
            }
        });
        let state = State {
            context,
            decisions: Decisions::default(),
        };
        let thread = thread::Builder::new()
            .name("steady-notify".to_owned())
            .spawn(move || state.run(&notifications.0))?;
        Ok(Self {
            wake,
            thread: Some(thread),
        })
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        let _ = self.wake.send(Wake::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Whether each sink works, for diagnostics.
pub fn backends(sinks: &[Box<dyn Sink>]) -> Vec<BackendStatus> {
    sinks.iter().map(|sink| sink.status()).collect()
}

struct State {
    context: Context,
    decisions: Decisions,
}

impl State {
    fn run(mut self, inbox: &Receiver<Wake>) {
        let mut next = self.settle_turns();
        loop {
            let first = match next {
                Some(_) => inbox.recv_timeout(TICK),
                None => inbox.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            let mut has_changed = match first {
                Ok(wake) => {
                    let mut has_changed = false;
                    for wake in std::iter::once(wake).chain(inbox.try_iter()) {
                        match wake {
                            Wake::Fact(fact) => self.happened(fact),
                            Wake::Looked(object) => {
                                let actions = self.decisions.looked_at(&object);
                                self.carry_out(actions);
                            }
                            Wake::Deleted(thread_id) => {
                                let object = NotificationObject::Thread { thread_id };
                                let actions = self.decisions.deleted(&object);
                                self.carry_out(actions);
                            }
                            Wake::Changed => has_changed = true,
                            Wake::Stop => return,
                        }
                    }
                    has_changed
                }
                Err(RecvTimeoutError::Timeout) => false,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            has_changed |= next.is_some_and(|due_at| due_at <= (self.context.clock)());
            if has_changed {
                next = self.settle_turns();
            }
        }
    }

    /// Emits a fact for each Turn that is finished by now, and returns when to look again.
    fn settle_turns(&self) -> Option<Timestamp> {
        let now = (self.context.clock)();
        let database = &self.context.database;
        let settled = match database.read(turn_ends::any_pending) {
            Ok(false) => return None,
            Ok(true) => database.write(move |tx| turns::settle(tx, now)),
            Err(error) => Err(error),
        };
        settled.unwrap_or_else(|error| {
            tracing::error!(%error, "cannot check for finished Turns");
            None
        })
    }

    fn happened(&mut self, fact: NotificationFact) {
        let actions = match fact {
            NotificationFact::NeedsYouResolved { id } => self.decisions.resolved(&id),
            fact => {
                let event = match self.context.database.read(|it| describe(it, &fact)) {
                    Ok(Some(event)) => event,
                    // What it was about is gone.
                    Ok(None) => return,
                    Err(error) => {
                        tracing::error!(%error, ?fact, "cannot look up what to notify of");
                        return;
                    }
                };
                self.decide(&event)
            }
        };
        self.carry_out(actions);
    }

    fn decide(&mut self, event: &Event) -> Vec<Action> {
        let audiences: Vec<Audience> = self
            .context
            .sinks
            .iter()
            .enumerate()
            .map(|(sink, it)| Audience {
                sink,
                recipients: it.recipients(),
            })
            .collect();
        let views = decision::view_of(&event.object)
            .map(|object| self.context.view_activity.views_of(&object))
            .unwrap_or_default();
        let settings = self.context.settings.current();
        let situation = Situation {
            now: (self.context.clock)(),
            settings: settings.get::<Switches>(),
            views: &views,
            audiences: &audiences,
        };
        self.decisions.happened(event, situation)
    }

    fn carry_out(&self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::Deliver { to, notification } => {
                    self.context.sinks[to.sink].deliver(&to.recipient, &notification);
                }
                Action::Withdraw { from, object } => {
                    self.context.sinks[from.sink].withdraw(&from.recipient, &object);
                }
            }
        }
    }
}

/// Looks up what a fact is about. `None` when that is gone, or there is nothing to tell.
fn describe(connection: &Connection, fact: &NotificationFact) -> rusqlite::Result<Option<Event>> {
    let of_thread = |thread_id: &ThreadId, kind, reason| {
        let object = NotificationObject::Thread {
            thread_id: thread_id.clone(),
        };
        of_object(connection, object, kind, reason, None)
    };
    let of_run = |run_id: &RunId, kind, reason| {
        let object = NotificationObject::Run {
            run_id: run_id.clone(),
        };
        of_object(connection, object, kind, reason, None)
    };
    match fact {
        NotificationFact::NeedsYouCreated { item } => of_needs_you(connection, item),
        NotificationFact::TurnFinished {
            thread_id,
            still_running,
            ..
        } => of_thread(
            thread_id,
            NotificationKind::TurnFinished,
            finished_reason(*still_running),
        ),
        NotificationFact::ThreadFailed {
            thread_id, reason, ..
        } => of_thread(
            thread_id,
            NotificationKind::ThreadFailed,
            with_reason("Failed", reason.as_deref()),
        ),
        NotificationFact::ResumedAtReset { thread_id, .. } => of_thread(
            thread_id,
            NotificationKind::ResumedAtReset,
            "Resumed after the usage limit reset".to_owned(),
        ),
        NotificationFact::RunFailed { run_id, reason, .. } => of_run(
            run_id,
            NotificationKind::RunFailed,
            with_reason("Run failed", reason.as_deref()),
        ),
        NotificationFact::RunFinished { run_id, reason, .. } => of_run(
            run_id,
            NotificationKind::RunFinished,
            with_reason("Run finished", reason.as_deref()),
        ),
        NotificationFact::NeedsYouResolved { .. } => Ok(None),
    }
}

fn of_needs_you(connection: &Connection, item: &Item) -> rusqlite::Result<Option<Event>> {
    let kind = NotificationKind::NeedsYou;
    let title = &item.content.title;
    let reason = if item.kind == needs_you::Kind::APPROVAL {
        format!("Approval needed: {title}")
    } else if item.kind == needs_you::Kind::QUESTION {
        format!("Question: {title}")
    } else {
        title.clone()
    };
    let id = Some(item.id.clone());
    match &item.owner {
        Owner::Thread(thread_id) => {
            let object = NotificationObject::Thread {
                thread_id: thread_id.clone(),
            };
            of_object(connection, object, kind, reason, id)
        }
        Owner::Run(run_id) => {
            let object = NotificationObject::Run {
                run_id: run_id.clone(),
            };
            of_object(connection, object, kind, reason, id)
        }
        Owner::Environment => Ok(Some(Event {
            kind,
            object: NotificationObject::NeedsYou {
                item_id: item.id.clone(),
            },
            subject: title.clone(),
            environment: None,
            reason: item.content.summary.clone().unwrap_or_default(),
            last_message: None,
            needs_you_id: id,
        })),
    }
}

/// An event about a Thread or a Run, by what that is called now.
fn of_object(
    connection: &Connection,
    object: NotificationObject,
    kind: NotificationKind,
    reason: String,
    needs_you_id: Option<String>,
) -> rusqlite::Result<Option<Event>> {
    let (subject, last_message) = match &object {
        NotificationObject::Thread { thread_id } => {
            let Some(thread) = threads::get(connection, thread_id)? else {
                return Ok(None);
            };
            let title = thread.title.filter(|title| !title.trim().is_empty());
            (
                title.unwrap_or_else(|| "Untitled thread".to_owned()),
                thread_log::last_assistant_text(connection, thread_id)?,
            )
        }
        NotificationObject::Run { run_id } => {
            let Some(run) = workflows::run(connection, &stead_engine::RunId::new(run_id.as_str()))?
            else {
                return Ok(None);
            };
            let subject = match run.title.filter(|title| !title.trim().is_empty()) {
                Some(title) => format!("{} — {title}", run.workflow),
                None => run.workflow.to_string(),
            };
            (subject, None)
        }
        _ => return Ok(None),
    };
    Ok(Some(Event {
        kind,
        object,
        subject,
        environment: None,
        reason,
        last_message,
        needs_you_id,
    }))
}

fn with_reason(what: &str, reason: Option<&str>) -> String {
    match reason.map(str::trim).filter(|reason| !reason.is_empty()) {
        Some(reason) => format!("{what}: {reason}"),
        None => what.to_owned(),
    }
}

/// That a Turn finished, and how much still runs.
fn finished_reason(still_running: StillRunning) -> String {
    let count = |count: usize, one: &str| match count {
        0 => None,
        1 => Some(format!("1 {one}")),
        _ => Some(format!("{count} {one}s")),
    };
    let running = [
        count(still_running.commands, "command"),
        count(still_running.monitors, "monitor"),
    ];
    let running: Vec<String> = running.into_iter().flatten().collect();
    if running.is_empty() {
        "Turn finished".to_owned()
    } else {
        format!("Turn finished, {} still running", running.join(" and "))
    }
}
