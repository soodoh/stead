//! Usage-limit recovery: `thread_resume_now`, `thread_resume_at_reset`, durable reset timers,
//! fixed retry backoff (2, 5, then 15 minutes), and cancellation.
//!
//! When a scheduled resume fires, Steady sends a silent tentative probe to the Harness. If the
//! Harness refuses with another usage limit:
//! - if the new reset time is in the future, Steady waits for it (resetting the retry index to 0);
//! - otherwise Steady retries after 2, 5, then 15 minutes (persisted in SQLite across restarts);
//! - once retries run out, the Thread stays `waiting_for_reset` with `UsageLimitResume::Refused`
//!   and emits one [`NotificationFact::ThreadFailed`].
//!
//! Retries add nothing visible to the Thread log, and [`NotificationFact::ResumedAtReset`] is
//! emitted only once a scheduled resume actually works. `thread_resume_now` is never retried, and
//! other errors fail as usual. Stop, a new message, `thread_resume_now`, or a profile switch
//! cancels any remaining retries.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use stead_harness::{Command, CommandBody, CommandId, ContentBlock};
use stead_protocol::Timestamp;
use stead_protocol::request::{ErrorCode, Outcome, ResponseBody};
use stead_protocol::thread::UsageLimitResume;
use stead_protocol::thread_log::{
    EntryBody, Item, ItemId, ItemKind, MessageSender, Origin, SteadReason, SteadReasonKind,
    ThreadId,
};

use crate::connections::Clock;
use crate::database::stead_messages as db_stead_messages;
use crate::database::{
    Database, WriteTx, harness_sessions, outbox, thread_queue, threads, usage_limit_resumes,
};
use crate::mapper::{MappedEntry, MappingState};
use crate::notifications::NotificationFact;
use crate::profile::{ProfileSource, Profiles};
use crate::threads::messages::{self, Delivery, Message};
use crate::threads::stead_messages::{self, OPENING, SteadMessage};
use crate::threads::{self as thread_requests, index, lifecycle, queue};

/// Fixed retry delays (2, 5, then 15 minutes) when a scheduled resume hits the usage limit again
/// without a future reset time.
pub const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(2 * 60),
    Duration::from_secs(5 * 60),
    Duration::from_secs(15 * 60),
];

/// How often the timer monitor re-reads Steady's clock while a timer is armed, so tests that
/// advance a fake clock fire due timers promptly.
const TICK: Duration = Duration::from_millis(50);

const RESUME_NOW_TEXT: &str = "Continue from where you left off.";
const RESUME_AT_RESET_TEXT: &str = "The usage limit has reset. Continue from where you left off.";

/// Tells the [`Monitor`] that a durable usage-limit timer changed.
#[derive(Clone)]
pub struct Notifier(Sender<()>);

impl Notifier {
    /// Wakes the monitor so it re-checks scheduled timers. Never blocks.
    pub fn changed(&self) {
        let _ = self.0.send(());
    }
}

/// What the [`Notifier`] wakes. Taken by [`Monitor::start`].
pub struct Notifications(Receiver<()>);

/// Creates a [`Notifier`] / [`Notifications`] pair.
pub fn notifier() -> (Notifier, Notifications) {
    let (sender, receiver) = mpsc::channel();
    (Notifier(sender), Notifications(receiver))
}

/// Background thread that fires durable `Resume at reset` timers and retries when due.
pub struct Monitor {
    wake: Sender<()>,
    is_stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    /// Starts the durable usage-limit timer monitor.
    pub fn start(
        database: Arc<Database>,
        clock: Clock,
        profiles: ProfileSource,
        notifier: &Notifier,
        notifications: Notifications,
    ) -> io::Result<Self> {
        let is_stopping = Arc::new(AtomicBool::new(false));
        let state = State {
            database,
            clock,
            profiles,
            is_stopping: Arc::clone(&is_stopping),
        };
        let thread = thread::Builder::new()
            .name("steady-usage-limits".to_owned())
            .spawn(move || state.run(&notifications.0))?;
        Ok(Self {
            wake: notifier.0.clone(),
            is_stopping,
            thread: Some(thread),
        })
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.is_stopping.store(true, Ordering::SeqCst);
        let _ = self.wake.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct State {
    database: Arc<Database>,
    clock: Clock,
    profiles: ProfileSource,
    is_stopping: Arc<AtomicBool>,
}

impl State {
    fn run(&self, inbox: &Receiver<()>) {
        loop {
            if self.is_stopping.load(Ordering::SeqCst) {
                return;
            }
            let next = match fire_due(&self.database, &self.profiles, (self.clock)()) {
                Ok(next) => next,
                Err(error) => {
                    tracing::error!(%error, "cannot check usage-limit resume timers");
                    None
                }
            };
            loop {
                if self.is_stopping.load(Ordering::SeqCst) {
                    return;
                }
                let wait = match next {
                    Some(_) => inbox.recv_timeout(TICK),
                    None => match inbox.recv() {
                        Ok(()) => Ok(()),
                        Err(_) => Err(RecvTimeoutError::Disconnected),
                    },
                };
                match wait {
                    Ok(()) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => {}
                }
                let now = (self.clock)();
                if next.is_some_and(|due| due <= now) {
                    break;
                }
            }
            while inbox.try_recv().is_ok() {}
        }
    }
}

/// Answers `thread_resume_now`: resumes a Thread waiting for a usage-limit reset immediately,
/// cancelling any scheduled resume or retries. Never retried automatically if the limit hits
/// again.
pub fn resume_now(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(thread_requests::refuse(
            ErrorCode::UnknownThread,
            "there is no such Thread",
        ));
    }
    let mut mapping = harness_sessions::mapping(tx, thread_id)?;
    if !mapping.is_waiting_for_reset() {
        return Ok(thread_requests::refuse(
            ErrorCode::NotWaitingForReset,
            "the Thread isn't waiting for a usage-limit reset",
        ));
    }

    lifecycle::on_owner_message(tx, thread_id, now)?;
    harness_sessions::set_suggested_reply(tx, thread_id, None)?;
    usage_limit_resumes::clear(tx, thread_id)?;
    let mut promoted = false;
    if let Some(cmd_id) = mapping.scheduled_resume_command().cloned() {
        let taken_back = outbox::take_back(tx, &cmd_id)?;
        if taken_back {
            if let Some(item_id) = mapping.discard_scheduled_resume() {
                db_stead_messages::put_back(tx, thread_id, &item_id)?;
            }
            harness_sessions::set_mapping(tx, thread_id, &mapping)?;
        } else if mapping.is_scheduled_resume_suppressed() {
            // The probe was already refused/cancelled and its TurnFinished is still in flight;
            // keep it marked cancelled so that TurnFinished is absorbed silently rather than
            // orphaning a TurnFinished entry in the log.
            mapping.cancel_scheduled_resume();
            harness_sessions::set_mapping(tx, thread_id, &mapping)?;
        } else {
            let buffered = mapping.promote_scheduled_resume();
            for entry in buffered {
                crate::database::thread_log::append(
                    tx,
                    thread_id,
                    crate::database::thread_log::NewEntry {
                        timestamp: now,
                        turn_id: entry.turn_id,
                        body: entry.body,
                    },
                )?;
            }
            harness_sessions::set_mapping(tx, thread_id, &mapping)?;
            threads::set_state(tx, thread_id, mapping.thread_state())?;
            threads::set_resets_at(tx, thread_id, None)?;
            promoted = true;
        }
    }

    if !promoted {
        if mapping.is_scheduled_resume_suppressed() {
            // The prior refused/cancelled probe is still unwinding; clear the usage limit and
            // release any held queue. When user messages are already queued, releasing the queue
            // resumes the Thread directly with the user's message instead of appending a stray
            // trailing Resume now Turn behind them.
            mapping.clear_usage_limit();
            harness_sessions::set_mapping(tx, thread_id, &mapping)?;
            threads::set_state(tx, thread_id, mapping.thread_state())?;
            threads::set_resets_at(tx, thread_id, None)?;
            queue::release(tx, thread_id, now)?;
            if !thread_queue::has_messages(tx, thread_id)? {
                stead_messages::queue(
                    tx,
                    thread_id,
                    SteadMessage {
                        text: RESUME_NOW_TEXT.to_owned(),
                        reasons: vec![SteadReason {
                            kind: SteadReasonKind::UsageLimitReset,
                            threads: Vec::new(),
                        }],
                    },
                    profiles,
                    now,
                )?;
            }
        } else {
            let item_id = ItemId::new(thread_requests::fresh_id(now)?.to_string());
            let message = Message {
                id: item_id,
                text: format!("{OPENING}\n\n{RESUME_NOW_TEXT}"),
                attachments: Vec::new(),
                sender: Some(MessageSender::Stead {
                    reasons: vec![SteadReason {
                        kind: SteadReasonKind::UsageLimitReset,
                        threads: Vec::new(),
                    }],
                }),
            };
            messages::write_and_send(tx, thread_id, message, Delivery::Prompt, now)?;
            queue::release(tx, thread_id, now)?;
        }
    } else {
        queue::release(tx, thread_id, now)?;
    }

    index::publish(tx, thread_id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadResumed))
}

/// Answers `thread_resume_at_reset`: persists a durable timer to resume the Thread at its
/// recorded usage-limit reset time.
pub fn resume_at_reset(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let Some(meta) = threads::metadata(tx, thread_id)? else {
        return Ok(thread_requests::refuse(
            ErrorCode::UnknownThread,
            "there is no such Thread",
        ));
    };
    let mapping = harness_sessions::mapping(tx, thread_id)?;
    if !mapping.is_waiting_for_reset() {
        return Ok(thread_requests::refuse(
            ErrorCode::NotWaitingForReset,
            "the Thread isn't waiting for a usage-limit reset",
        ));
    }
    if matches!(meta.usage_limit_resume, Some(UsageLimitResume::Refused)) {
        return Ok(thread_requests::refuse(
            ErrorCode::NotWaitingForReset,
            "the scheduled resume was already refused; use Resume now or switch profiles",
        ));
    }
    let Some(resets_at) = meta.resets_at else {
        return Ok(thread_requests::refuse(
            ErrorCode::NoResetTime,
            "the Thread's usage limit carried no reset time",
        ));
    };
    if let Some(UsageLimitResume::Scheduled { resume_at, .. }) = meta.usage_limit_resume {
        if lifecycle::reactivate_if_archived(tx, thread_id, now)? {
            index::publish(tx, thread_id, profiles, now)?;
        }
        return Ok(Outcome::Result(ResponseBody::ThreadResumeScheduled {
            resume_at,
        }));
    }
    if !lifecycle::reactivate_if_archived(tx, thread_id, now)? {
        lifecycle::on_owner_message(tx, thread_id, now)?;
    }
    usage_limit_resumes::set_scheduled(tx, thread_id, resets_at, 0)?;
    index::publish(tx, thread_id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadResumeScheduled {
        resume_at: resets_at,
    }))
}

/// Cancels any scheduled resume / retries for `thread_id`.
///
/// - When `clear_waiting_for_reset` is `false` (used by `thread_stop`), only an active scheduled
///   timer or in-flight tentative probe is cancelled; the Thread stays `waiting_for_reset` with
///   its `resets_at` intact, and an already-`Refused` state is left untouched.
/// - When `clear_waiting_for_reset` is `true` (used by new messages, profile switch, Fresh
///   session, and Rewind), any `usage_limit_resumes` row (scheduled or refused), `usage_limited`
///   flag, and `resets_at` are cleared.
///
/// Returns `true` if a scheduled timer or in-flight probe was cancelled.
pub fn cancel(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    clear_waiting_for_reset: bool,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    let existing = usage_limit_resumes::get(tx, thread_id)?;
    let had_scheduled = matches!(existing, Some(UsageLimitResume::Scheduled { .. }));
    let mut mapping = harness_sessions::mapping(tx, thread_id)?;
    let had_uncancelled_probe =
        mapping.has_scheduled_resume() && !mapping.is_scheduled_resume_cancelled();

    if clear_waiting_for_reset || had_scheduled {
        usage_limit_resumes::clear(tx, thread_id)?;
    }

    if had_uncancelled_probe && let Some(cmd_id) = mapping.scheduled_resume_command().cloned() {
        if mapping.is_scheduled_resume_suppressed() {
            // Already refused by a UsageLimit event and awaiting TurnFinished: mark cancelled
            // without sending a redundant Interrupt so TurnFinished does not re-arm retries.
            mapping.cancel_scheduled_resume();
        } else if outbox::take_back(tx, &cmd_id)? {
            if let Some(item_id) = mapping.discard_scheduled_resume() {
                db_stead_messages::put_back(tx, thread_id, &item_id)?;
            }
        } else if mapping.is_working_visible() {
            // A visible non-probe Turn (e.g. `BackgroundWork`) is running right now; never
            // interrupt it. Ask the adapter to withdraw the held probe if possible, and defer
            // `Command::Interrupt` until the cancelled probe actually opens a Turn of its own.
            mapping.cancel_scheduled_resume_deferred();
            if messages::can_ask_back(tx, thread_id, &cmd_id)? {
                outbox::push(
                    tx,
                    thread_id,
                    &Command::new(
                        CommandId::new(thread_requests::fresh_id(now)?.to_string()),
                        CommandBody::WithdrawSteer { steer: cmd_id },
                    ),
                )?;
            }
        } else {
            mapping.cancel_scheduled_resume();
            outbox::push(
                tx,
                thread_id,
                &Command::interrupt(CommandId::new(thread_requests::fresh_id(now)?.to_string())),
            )?;
        }
    }

    if clear_waiting_for_reset {
        mapping.clear_usage_limit();
        threads::set_resets_at(tx, thread_id, None)?;
        db_stead_messages::forget(tx, thread_id, &SteadReasonKind::UsageLimitReset)?;
    }

    if had_uncancelled_probe || clear_waiting_for_reset {
        harness_sessions::set_mapping(tx, thread_id, &mapping)?;
        threads::set_state(tx, thread_id, mapping.thread_state())?;
    }
    if had_scheduled || had_uncancelled_probe || clear_waiting_for_reset {
        tx.recheck_archive();
    }

    Ok(had_scheduled || had_uncancelled_probe)
}

/// Called from `ingest` when an in-flight scheduled resume probe was refused by the usage limit.
pub(crate) fn on_scheduled_resume_refused(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    limit: Option<String>,
    new_resets_at: Option<Timestamp>,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let Some(UsageLimitResume::Scheduled { retry, .. }) = usage_limit_resumes::get(tx, thread_id)?
    else {
        return Ok(());
    };
    if let Some(future_reset) = new_resets_at.filter(|ts| *ts > now) {
        threads::set_resets_at(tx, thread_id, Some(future_reset))?;
        usage_limit_resumes::set_scheduled(tx, thread_id, future_reset, 0)?;
        return Ok(());
    }
    if let Some(&delay) = RETRY_DELAYS.get(retry as usize) {
        let next_at = after(now, delay);
        usage_limit_resumes::set_scheduled(tx, thread_id, next_at, retry + 1)?;
        return Ok(());
    }
    // All 3 retries (2m, 5m, 15m) ran out: keep the Thread in `waiting_for_reset`, mark its
    // resume as refused, and emit one `thread_failed` notification fact.
    usage_limit_resumes::set_refused(tx, thread_id)?;
    let reason = match limit {
        Some(name) => format!("Scheduled resume was refused by the `{name}` usage limit"),
        None => "Scheduled resume was refused by the usage limit".to_owned(),
    };
    tx.notify(NotificationFact::ThreadFailed {
        thread_id: thread_id.clone(),
        reason: Some(reason),
        at: now,
    });
    Ok(())
}

/// Fires every scheduled timer whose `resume_at <= now` and returns the next future `resume_at`
/// to wait for, if any.
pub fn fire_due(
    database: &Database,
    profiles: &ProfileSource,
    now: Timestamp,
) -> rusqlite::Result<Option<Timestamp>> {
    let due = database.read(|connection| {
        let mut ready = Vec::new();
        for timer in usage_limit_resumes::due(connection, now)? {
            let mapping = harness_sessions::mapping(connection, &timer.thread_id)?;
            if !mapping.can_fire_scheduled_resume() {
                continue;
            }
            ready.push(timer);
        }
        Ok(ready)
    })?;
    for timer in due {
        let thread_id = timer.thread_id;
        let current_profiles = profiles.current();
        database.write(move |tx| fire_one(tx, &thread_id, &current_profiles, now))?;
    }
    // Find the earliest remaining scheduled timer that isn't already running or blocked on a
    // live Turn or approval/question; clearing any of those wakes the monitor directly.
    database.read(|connection| {
        let mut next: Option<Timestamp> = None;
        for timer in usage_limit_resumes::all_scheduled(connection)? {
            let mapping = harness_sessions::mapping(connection, &timer.thread_id)?;
            if !mapping.can_fire_scheduled_resume() {
                continue;
            }
            next = Some(next.map_or(timer.resume_at, |cur| cur.min(timer.resume_at)));
        }
        Ok(next)
    })
}

fn fire_one(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let Some(UsageLimitResume::Scheduled { resume_at, .. }) =
        usage_limit_resumes::get(tx, thread_id)?
    else {
        return Ok(());
    };
    if resume_at > now {
        return Ok(());
    }
    if threads::state(tx, thread_id)?.is_none() {
        usage_limit_resumes::clear(tx, thread_id)?;
        return Ok(());
    }
    if threads::is_archived(tx, thread_id)? {
        usage_limit_resumes::clear(tx, thread_id)?;
        index::publish(tx, thread_id, profiles, now)?;
        return Ok(());
    }
    let mut mapping = harness_sessions::mapping(tx, thread_id)?;
    if !mapping.is_usage_limited() {
        usage_limit_resumes::clear(tx, thread_id)?;
        index::publish(tx, thread_id, profiles, now)?;
        return Ok(());
    }
    if !mapping.can_fire_scheduled_resume() {
        return Ok(());
    }

    let item_id = ItemId::new(thread_requests::fresh_id(now)?.to_string());
    let command_id = CommandId::new(thread_requests::fresh_id(now)?.to_string());
    let mut text = format!("{OPENING}\n\n{RESUME_AT_RESET_TEXT}");
    let mut reasons = vec![SteadReason {
        kind: SteadReasonKind::UsageLimitReset,
        threads: Vec::new(),
    }];
    let waiting_notes = db_stead_messages::waiting_notes(tx, thread_id)?;
    if !waiting_notes.is_empty() {
        for note in waiting_notes {
            text.push_str("\n\n");
            text.push_str(&note.text);
            reasons.extend(note.reasons);
        }
        db_stead_messages::sent_notes(tx, thread_id, &item_id)?;
    }
    let session_index = thread_requests::next_message_session(tx, thread_id)?;
    let user_entry = MappedEntry {
        turn_id: None,
        body: EntryBody::Create {
            item: Item {
                id: item_id.clone(),
                turn_id: None,
                scope: None,
                session_index,
                anchor: None,
                origin: Origin::Live,
                rewound_by: None,
                resolution: None,
                kind: ItemKind::UserMessage {
                    text: text.clone(),
                    attachments: Vec::new(),
                    withdrawn: false,
                    sender: Some(MessageSender::Stead { reasons }),
                },
            },
        },
    };
    mapping.begin_scheduled_resume(command_id.clone(), item_id, user_entry);
    harness_sessions::set_mapping(tx, thread_id, &mapping)?;
    outbox::push(
        tx,
        thread_id,
        &Command::new(
            command_id,
            CommandBody::Prompt {
                content: vec![ContentBlock::text(text)],
            },
        ),
    )
}

/// Wakes the scheduled-resume monitor when `thread_id` has a scheduled timer and is now free to
/// fire it (no Turn, unread message, probe, or blocking request in flight).
pub(crate) fn wake_if_ready(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    mapping: &MappingState,
) -> rusqlite::Result<()> {
    if mapping.is_usage_limited()
        && mapping.can_fire_scheduled_resume()
        && matches!(
            usage_limit_resumes::get(tx, thread_id)?,
            Some(UsageLimitResume::Scheduled { .. })
        )
    {
        tx.usage_limits_changed();
    }
    Ok(())
}

/// Returns `at + delay`, clamped to the maximum representable [`Timestamp`].
pub(crate) fn after(at: Timestamp, delay: Duration) -> Timestamp {
    let millis = i64::try_from(delay.as_millis()).unwrap_or(i64::MAX);
    Timestamp::from_unix_millis(at.unix_millis().saturating_add(millis)).unwrap_or(at)
}
