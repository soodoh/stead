//! When a completed Turn counts as finished, which is when the user is told.
//!
//! A Thread may go on by itself after its Turn has ended, so the end is held:
//!
//! - while Subagents or other agent work run in the background, or a Delegated thread hasn't
//!   finished its task. Commands and monitors don't hold it;
//! - then for [`GRACE`] more, in which the Harness may start a Turn for what came of it, or the
//!   Thread be sent the results.
//!
//! A new Turn takes the place of the held one, and its own end is judged alike. The wait also counts
//! from an agent that ended just before the Turn did. An end that nothing holds goes out at once.
//!
//! A Delegated thread's end is its parent's business, so nobody is told of it. Here it only marks
//! the task as done, after the same wait. Every kind of Background work holds that, and so does
//! anything that waits for the user. What the owner has it do after that is like any other Thread's
//! work.
//!
//! A Thread that is stopped, archived, rewound or given a Fresh session has nothing more to tell of
//! the Turn before. When its Harness's process ends while Background work or an open request still
//! held a Turn, the Thread failed instead.
//!
//! All of it is in the database, so it goes on after a restart. What starts and ends a hold is noted
//! as it happens, because it can all be over by the time that the monitor looks.

use std::time::Duration;

use rusqlite::Connection;
use stead_protocol::Timestamp;
use stead_protocol::thread::{ThreadParent, ThreadState};
use stead_protocol::thread_log::{ThreadId, TurnId};

use super::NotificationFact;
use crate::database::turn_ends::{self, TurnEnd};
use crate::database::{
    WriteTx, harness_sessions, needs_you, stead_messages, thread_queue, threads,
};
use crate::mapper::MappingState;
use crate::needs_you::Owner;
use crate::usage_limits::after;

/// How long the Harness has to start a Turn once nothing holds the last one's end any more.
pub const GRACE: Duration = Duration::from_secs(10);

/// A Turn started, by a message of the owner's or not. The end of the one before no longer matters.
pub(crate) fn started(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    by_owner: bool,
) -> rusqlite::Result<()> {
    let end = turn_ends::get(tx, thread_id)?;
    let mut started = end.without_turn();
    if by_owner {
        // A Turn that the Harness or Stead starts goes on with what the last one was for.
        started.for_owner = end.task_done;
    }
    if started != end {
        turn_ends::set(tx, thread_id, &started)?;
    }
    Ok(())
}

/// What was lost when a Harness's process ended while holding the end of a Turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LostHold {
    /// Subagents or other background agent work.
    Agents,
    /// Non-agent Background work (commands or monitors) on a Delegated thread's task.
    BackgroundWork,
    /// An open Harness request (such as a non-blocking question) on a Delegated thread's task.
    OpenRequest,
}

impl LostHold {
    /// Default failure reason when the process ended without reporting one.
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Agents => "The Harness ended while Subagents still worked",
            Self::BackgroundWork => "The Harness ended while Background work still ran",
            Self::OpenRequest => "The Harness ended while waiting for an answer",
        }
    }
}

/// What a Thread's Harness runs in the background.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Work {
    /// Whether agents do.
    has_agents: bool,
    /// Whether anything does.
    has_any: bool,
}

impl Work {
    pub(crate) fn of(state: &MappingState) -> Self {
        Self {
            has_agents: state.has_background_agents(),
            has_any: state.has_background_work(),
        }
    }

    /// Whether any of what holds a Turn's end runs.
    fn holds(self, is_task: bool) -> bool {
        if is_task {
            self.has_any
        } else {
            self.has_agents
        }
    }

    /// Whether the last of what holds a Turn's end is no longer in `now`.
    fn has_ended(self, now: Self, is_task: bool) -> bool {
        self.holds(is_task) && !now.holds(is_task)
    }
}

/// Notes that the last of the work that holds a Turn's end is over, if that is the difference
/// between `before` and the `state` now. The Harness may start a Turn for that.
pub(crate) fn work_changed(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    before: Work,
    state: &MappingState,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let work = Work::of(state);
    if work == before {
        return Ok(());
    }
    let mut end = turn_ends::get(tx, thread_id)?;
    let is_task = is_task(tx, thread_id, &end)?;
    if !before.has_ended(work, is_task) {
        return Ok(());
    }
    end.agents_ended_at = Some(now);
    if end.turn_id.is_some() {
        end.held = true;
        end.due_at = if is_held(tx, thread_id, state, is_task)? {
            None
        } else {
            Some(after(now, GRACE))
        };
    }
    turn_ends::set(tx, thread_id, &end)
}

/// A Turn ended, and wasn't interrupted and didn't fail. The Thread is in `state` since.
pub(crate) fn completed(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    turn_id: TurnId,
    state: &MappingState,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let mut end = turn_ends::get(tx, thread_id)?;
    end.turn_id = Some(turn_id);
    let is_task = is_task(tx, thread_id, &end)?;
    if is_held(tx, thread_id, state, is_task)? {
        end.held = true;
        end.due_at = None;
    } else {
        let from = if is_task {
            Some(now)
        } else {
            end.agents_ended_at
        };
        let due_at = from.map(|from| after(from, GRACE));
        end.due_at = due_at.filter(|due_at| *due_at > now);
        end.held = end.due_at.is_some();
    }
    turn_ends::set(tx, thread_id, &end)
}

/// The Harness's process ended, with the work that it still ran `before` and whether it had open
/// Harness requests. Returns what held the end of a Turn and was lost with the process, if
/// anything. Nothing comes of that Turn any more, so its end needs no telling.
pub(crate) fn work_lost(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    before: Work,
    had_open_requests: bool,
) -> rusqlite::Result<Option<LostHold>> {
    let end = turn_ends::get(tx, thread_id)?;
    if end.turn_id.is_none() {
        return Ok(None);
    }
    let lost = if before.has_agents {
        Some(LostHold::Agents)
    } else if is_task(tx, thread_id, &end)? {
        if before.has_any {
            Some(LostHold::BackgroundWork)
        } else if had_open_requests {
            Some(LostHold::OpenRequest)
        } else {
            None
        }
    } else {
        None
    };
    if lost.is_some() {
        forget(tx, thread_id)?;
    }
    Ok(lost)
}

/// Something else came of the last Turn's end, or the user was done with it, so it needs no telling.
pub(crate) fn forget(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    let end = turn_ends::get(tx, thread_id)?;
    let forgotten = end.without_turn();
    if forgotten == end {
        return Ok(());
    }
    if end.turn_id.is_some() {
        // The automatic archive waits for the end of a Turn.
        tx.recheck_archive();
    }
    turn_ends::set(tx, thread_id, &forgotten)
}

/// The Thread was archived, which marks it as done, and with it a Delegated thread's task.
pub(crate) fn archived(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    let mut end = turn_ends::get(tx, thread_id)?.without_turn();
    end.task_done |= is_delegated(tx, thread_id)?;
    turn_ends::set(tx, thread_id, &end)
}

/// Emits [`NotificationFact::TurnFinished`] for each Turn whose end nothing holds any more, and
/// returns when to look again, if a wait is under way. Until then, only a change to a Thread can
/// make a difference.
pub(crate) fn settle(tx: &mut WriteTx<'_>, now: Timestamp) -> rusqlite::Result<Option<Timestamp>> {
    let mut next: Option<Timestamp> = None;
    let mut is_any_done = true;
    // A Delegated thread that is done can release its parent, whose wait then starts.
    while std::mem::take(&mut is_any_done) {
        next = None;
        for (thread_id, end) in turn_ends::pending(tx)? {
            match settle_one(tx, &thread_id, end, now)? {
                Settled::Held => {}
                Settled::Waits(due_at) => next = Some(next.map_or(due_at, |it| it.min(due_at))),
                Settled::Done => is_any_done = true,
            }
        }
    }
    Ok(next)
}

enum Settled {
    Held,
    Waits(Timestamp),
    Done,
}

fn settle_one(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    mut end: TurnEnd,
    now: Timestamp,
) -> rusqlite::Result<Settled> {
    let mapping = harness_sessions::mapping(tx, thread_id)?;
    // The next Turn is about to start, and takes this one's place.
    if mapping.is_working() {
        return Ok(Settled::Held);
    }
    let is_task = is_task(tx, thread_id, &end)?;
    if is_held(tx, thread_id, &mapping, is_task)? {
        if !end.held || end.due_at.is_some() {
            end.held = true;
            end.due_at = None;
            turn_ends::set(tx, thread_id, &end)?;
        }
        return Ok(Settled::Held);
    }
    if end.held {
        let due_at = match end.due_at {
            Some(due_at) => due_at,
            None => {
                let due_at = after(now, GRACE);
                end.due_at = Some(due_at);
                turn_ends::set(tx, thread_id, &end)?;
                due_at
            }
        };
        if due_at > now {
            return Ok(Settled::Waits(due_at));
        }
    }
    let mut told = end.without_turn();
    told.task_done |= is_task;
    turn_ends::set(tx, thread_id, &told)?;
    tx.recheck_archive();
    if let Some(turn_id) = end.turn_id
        && !is_task
    {
        tx.notify(NotificationFact::TurnFinished {
            thread_id: thread_id.clone(),
            turn_id,
            still_running: mapping.still_running(),
            at: now,
        });
    }
    Ok(Settled::Done)
}

fn is_delegated(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    let thread = threads::get(connection, thread_id)?;
    let parent = thread.and_then(|thread| thread.parent);
    Ok(matches!(
        parent.as_deref(),
        Some(ThreadParent::Delegated { .. })
    ))
}

/// Whether the Thread, which stands as `end` says, works for the Thread that delegated to it.
fn is_task(connection: &Connection, thread_id: &ThreadId, end: &TurnEnd) -> rusqlite::Result<bool> {
    Ok(!end.for_owner && is_delegated(connection, thread_id)?)
}

/// Whether more is to come of a Turn that has ended, before any wait.
fn is_held(
    connection: &Connection,
    thread_id: &ThreadId,
    state: &MappingState,
    is_task: bool,
) -> rusqlite::Result<bool> {
    let is_busy = if is_task {
        state.has_background_work() || waits_for_user(connection, thread_id, state)?
    } else {
        state.has_background_agents()
    };
    Ok(is_busy || awaits_delegated(connection, thread_id)?)
}

/// Whether a request of the Thread's agent is open, or anything else about it is in Needs you, such
/// as a Secret request.
fn waits_for_user(
    connection: &Connection,
    thread_id: &ThreadId,
    state: &MappingState,
) -> rusqlite::Result<bool> {
    let owner = Owner::Thread(thread_id.clone());
    Ok(state.has_open_requests() || !needs_you::ids_of(connection, &owner)?.is_empty())
}

/// Whether a Thread that this one delegated to, at any depth, hasn't finished its task.
///
/// One whose last Turn failed or was stopped has nothing more to come by itself, so it holds nobody
/// up unless something of it still runs or waits. Neither does one that is archived. One that works
/// on for the owner is done with its task.
fn awaits_delegated(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    for child in threads::delegated_by(connection, thread_id)? {
        if threads::is_archived(connection, &child)? {
            continue;
        }
        let end = turn_ends::get(connection, &child)?;
        if end.task_done {
            continue;
        }
        if end.turn_id.is_some()
            || is_at_work(connection, &child)?
            || awaits_delegated(connection, &child)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_at_work(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    if threads::state(connection, thread_id)? == Some(ThreadState::SetupFailed) {
        return Ok(false);
    }
    let mapping = harness_sessions::mapping(connection, thread_id)?;
    if mapping.is_working()
        || mapping.has_background_work()
        || waits_for_user(connection, thread_id, &mapping)?
    {
        return Ok(true);
    }
    let queue = thread_queue::get(connection, thread_id)?;
    Ok(!queue.held
        && (!queue.messages.is_empty() || stead_messages::any_waiting(connection, thread_id)?))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::{Arc, Mutex};

    use stead_harness::request::{OptionId, Question, QuestionId, QuestionOption, RequestId};
    use stead_harness::{
        BackgroundWork, BackgroundWorkId, BackgroundWorkKind, BackgroundWorkReport, CommandId,
        Event, EventKind, SubagentOutcome, SubagentScope, TurnCause, TurnOutcome,
    };
    use stead_protocol::request::{Outcome, ResponseBody, RewindMode};
    use stead_protocol::thread_log::{EntryBody, Item, ItemId, ItemKind, Origin};
    use tempfile::TempDir;

    use super::*;
    use crate::database::{Database, MIGRATIONS, open_requests, thread_log};
    use crate::harnesses::{ProcessEnd, end_process, record_events};
    use crate::mapper::MappedEntry;
    use crate::needs_you::{Content, Kind, NewItem};
    use crate::profile::{ProfileSource, Profiles};
    use crate::settings::files::SettingsFiles;
    use crate::settings::registry;
    use crate::settings::watch::Watcher;
    use crate::threads::{self as requests, lifecycle};
    use BackgroundWorkKind::{Command, Monitor, Subagent};

    fn at(secs: i64) -> Timestamp {
        Timestamp::from_unix_millis(secs * 1_000).unwrap()
    }

    /// A Steady's database, whose Threads do what a test says at the time it says. Nothing settles
    /// the ends of their Turns but the test.
    struct World {
        database: Database,
        profiles: ProfileSource,
        _watcher: Watcher,
        threads: BTreeMap<&'static str, ThreadId>,
        facts: Arc<Mutex<Vec<NotificationFact>>>,
        _dir: TempDir,
    }

    impl World {
        fn new() -> Self {
            Self::with_settings("")
        }

        fn with_settings(settings_toml: &str) -> Self {
            let dir = TempDir::new().unwrap();
            let facts: Arc<Mutex<Vec<NotificationFact>>> = Arc::default();
            let heard = Arc::clone(&facts);
            let database = Database::open(
                &dir.path().join("steady.db"),
                &dir.path().join("progress"),
                MIGRATIONS,
                at(0),
                move |changes| {
                    let facts = changes.notification_facts.iter().cloned();
                    heard.lock().unwrap().extend(facts);
                },
            )
            .unwrap();
            fs::write(dir.path().join("steady.toml"), settings_toml).unwrap();
            let files = Arc::new(SettingsFiles::new(
                dir.path().join("steady.toml"),
                dir.path().join("secrets.json"),
                registry(),
            ));
            let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
            let profiles = ProfileSource {
                settings: watcher.settings().clone(),
                files,
                variables: Arc::new(|name| (name == "HOME").then(|| "/home/dev".into())),
            };
            Self {
                database,
                profiles,
                _watcher: watcher,
                threads: BTreeMap::new(),
                facts,
                _dir: dir,
            }
        }

        /// A Thread, or one that `parent` delegated to.
        fn thread(&mut self, name: &'static str, parent: Option<&str>) {
            let profiles = self.profiles.current();
            let parent = parent.map(|parent| self.threads[parent].clone());
            let id = self
                .database
                .write(move |tx| {
                    let new = requests::NewThread {
                        cwd: "/".to_owned(),
                        ..requests::NewThread::default()
                    };
                    let created = requests::create(tx, new, None, &profiles, at(0))?;
                    let Outcome::Result(ResponseBody::ThreadCreated { thread }) = created else {
                        panic!("the Thread wasn't created: {created:?}");
                    };
                    if let Some(thread_id) = parent {
                        let parent = ThreadParent::Delegated { thread_id };
                        let parent = serde_json::to_string(&parent).unwrap();
                        tx.execute(
                            "UPDATE threads SET parent = ?2, resume_any_lost_work = 1 WHERE id = ?1",
                            [thread.id.as_str(), &parent],
                        )?;
                    }
                    Ok(thread.id)
                })
                .unwrap();
            self.threads.insert(name, id);
        }

        fn write<T: Send + 'static>(
            &self,
            name: &str,
            change: impl FnOnce(&mut WriteTx<'_>, &ThreadId, &Profiles) -> rusqlite::Result<T>
            + Send
            + 'static,
        ) -> T {
            let (id, profiles) = (self.threads[name].clone(), self.profiles.current());
            self.database
                .write(move |tx| change(tx, &id, &profiles))
                .unwrap()
        }

        fn does(&self, name: &str, secs: i64, events: Vec<EventKind>) {
            let events: Vec<Event> = events.into_iter().map(Event::new).collect();
            self.write(name, move |tx, id, profiles| {
                record_events(tx, id, &events, false, profiles, at(secs))
            });
        }

        /// Looks at what is finished by then, and returns who is told of what.
        fn told(&self, secs: i64) -> Vec<String> {
            self.database.write(move |tx| settle(tx, at(secs))).unwrap();
            let name = |id: &ThreadId| *self.threads.iter().find(|(_, it)| *it == id).unwrap().0;
            let facts = std::mem::take(&mut *self.facts.lock().unwrap());
            let told = facts.iter().filter_map(|fact| match fact {
                NotificationFact::TurnFinished { thread_id, .. } => {
                    Some(format!("{} finished", name(thread_id)))
                }
                NotificationFact::ThreadFailed { thread_id, .. } => {
                    Some(format!("{} failed", name(thread_id)))
                }
                _ => None,
            });
            told.collect()
        }

        /// Everything that is told from `secs` on, however long it takes.
        fn told_from(&self, secs: i64) -> Vec<String> {
            let later = (0..6).flat_map(|wait| self.told(secs + wait * 10));
            later.collect()
        }

        fn needs_a_secret(&self, name: &str) {
            let created = self.write(name, |tx, id, _| {
                let item = NewItem {
                    id: "secret".to_owned(),
                    kind: Kind::new("secret_request"),
                    owner: Owner::Thread(id.clone()),
                    content: Content {
                        title: "A password".to_owned(),
                        ..Content::default()
                    },
                };
                crate::needs_you::create(tx, item, at(1))
            });
            created.unwrap();
        }

        fn take_facts(&self) -> Vec<NotificationFact> {
            std::mem::take(&mut *self.facts.lock().unwrap())
        }

        fn turn_end(&self, name: &str) -> TurnEnd {
            self.database
                .read(|it| turn_ends::get(it, &self.threads[name]))
                .unwrap()
        }

        fn is_done(&self, name: &str) -> bool {
            self.turn_end(name).task_done
        }
    }

    fn started() -> EventKind {
        EventKind::TurnStarted {
            cause: TurnCause::Message,
        }
    }

    fn finished() -> EventKind {
        EventKind::TurnFinished {
            outcome: TurnOutcome::Completed,
        }
    }

    fn failed() -> EventKind {
        EventKind::TurnFinished {
            outcome: TurnOutcome::Failed {
                error: "overloaded".to_owned(),
            },
        }
    }

    /// All that runs in the background from here on.
    fn runs(kinds: &[BackgroundWorkKind]) -> EventKind {
        let entry = |(at, kind): (usize, &BackgroundWorkKind)| BackgroundWork {
            id: BackgroundWorkId::new(format!("bg-{at}")),
            kind: *kind,
            description: "work".to_owned(),
            started_at: None,
        };
        EventKind::BackgroundWorkChanged {
            report: BackgroundWorkReport::Reported {
                entries: kinds.iter().enumerate().map(entry).collect(),
            },
        }
    }

    fn subagent_starts() -> EventKind {
        EventKind::SubagentStarted {
            subagent: SubagentScope::new("s"),
            call_id: None,
            description: "look".to_owned(),
            agent_type: None,
            prompt: None,
        }
    }

    fn subagent_ends() -> EventKind {
        EventKind::SubagentFinished {
            subagent: SubagentScope::new("s"),
            outcome: SubagentOutcome::Completed,
            result: None,
        }
    }

    fn asks_without_waiting() -> EventKind {
        let option = |id: &str| QuestionOption {
            id: OptionId::new(id),
            label: id.to_owned(),
            description: None,
            preview: None,
        };
        EventKind::QuestionAsked {
            request_id: RequestId::new("q"),
            call_id: None,
            questions: vec![Question {
                id: QuestionId::new("p"),
                header: None,
                text: "Which?".to_owned(),
                options: vec![option("a"), option("b")],
                multi_select: false,
                free_text: false,
                required: true,
                default: None,
                min_selected: None,
                max_selected: None,
            }],
            blocking: false,
        }
    }

    #[test]
    fn the_wait_counts_from_the_last_agent_and_not_from_one_before_it() {
        let mut world = World::new();
        world.thread("t", None);
        world.does("t", 0, vec![started(), runs(&[Subagent, Subagent])]);
        // One ends, and another starts right away.
        world.does("t", 1, vec![runs(&[])]);
        world.does("t", 1, vec![runs(&[Subagent])]);
        world.does("t", 2, vec![finished()]);
        // Nobody looks while the last one runs.
        world.does("t", 6, vec![runs(&[])]);
        assert_eq!(world.told(15), [""; 0]);
        assert_eq!(world.told(16), ["t finished"]);
    }

    #[test]
    fn a_tasks_wait_counts_from_the_end_of_its_last_command() {
        let mut world = World::new();
        world.thread("parent", None);
        world.thread("child", Some("parent"));
        world.does("child", 2, vec![started(), runs(&[Command]), finished()]);
        // Long after the Turn, with nobody looking, as while Steady is away.
        world.does("child", 60, vec![runs(&[])]);
        assert_eq!(world.told(69), [""; 0]);
        assert!(!world.is_done("child"));
        assert_eq!(world.told(70), [""; 0]);
        assert!(world.is_done("child"));
    }

    #[test]
    fn a_subagent_of_an_earlier_turn_counts_where_the_harness_reports_no_background_work() {
        let mut world = World::new();
        world.thread("t", None);
        world.does("t", 0, vec![started(), subagent_starts(), finished()]);
        world.does("t", 5, vec![started()]);
        let during_turn_two = world.write("t", |tx, id, _| harness_sessions::mapping(tx, id));
        assert!(during_turn_two.has_background_agents());
        assert!(during_turn_two.has_background_work());
        world.does("t", 20, vec![subagent_ends()]);
        world.does("t", 21, vec![finished()]);
        assert_eq!(world.told(29), [""; 0]);
        assert_eq!(world.told(30), ["t finished"]);

        // One of the Turn's own holds nothing up.
        world.thread("other", None);
        let own = vec![started(), subagent_starts(), subagent_ends(), finished()];
        world.does("other", 40, own);
        assert_eq!(world.told(40), ["other finished"]);
    }

    #[test]
    fn a_command_ends_without_a_wait() {
        let mut world = World::new();
        world.thread("t", None);
        world.does("t", 0, vec![started(), runs(&[Command]), finished()]);
        world.does("t", 1, vec![runs(&[])]);
        assert_eq!(world.told(1), ["t finished"]);
    }

    #[test]
    fn a_parent_waits_for_a_child_that_is_unfinished_in_any_way() {
        /// How the child gets there, and then out of it.
        type Step = fn(&mut World);
        let cases: [(&str, Step, Step); 5] = [
            (
                "an open question that its agent doesn't wait for",
                |world| {
                    world.does(
                        "child",
                        1,
                        vec![started(), asks_without_waiting(), finished()],
                    );
                },
                |world| {
                    world.write("child", |tx, id, _| {
                        let request = RequestId::new("q");
                        harness_sessions::update_mapping(tx, id, |mapping| {
                            mapping.resolve_request(&RequestId::new("q"));
                        })?;
                        let status = open_requests::RequestStatus::Dismissed;
                        open_requests::resolve(tx, id, &request, status, None, at(1_000))
                    });
                },
            ),
            (
                "a Secret request",
                |world| {
                    world.does("child", 1, vec![started(), finished()]);
                    world.needs_a_secret("child");
                },
                |world| {
                    world.write("child", |tx, _, _| {
                        crate::needs_you::resolve(tx, "secret", at(1_000))
                    });
                },
            ),
            (
                "a Secret request after its Turn failed",
                |world| {
                    world.does("child", 1, vec![started(), failed()]);
                    world.needs_a_secret("child");
                },
                |world| {
                    world.write("child", |tx, _, _| {
                        crate::needs_you::resolve(tx, "secret", at(1_000))
                    });
                },
            ),
            (
                "a command that outlived a Turn that failed",
                |world| {
                    world.does("child", 1, vec![started(), runs(&[Command]), failed()]);
                },
                |world| world.does("child", 1_000, vec![runs(&[])]),
            ),
            (
                "a Delegated thread of its own, although its own Turn failed",
                |world| {
                    world.thread("grandchild", Some("child"));
                    world.does("grandchild", 1, vec![started()]);
                    world.does("child", 1, vec![started(), failed()]);
                },
                |world| world.does("grandchild", 1_000, vec![finished()]),
            ),
        ];
        for (what, gets_there, gets_out) in cases {
            let mut world = World::new();
            world.thread("parent", None);
            world.thread("child", Some("parent"));
            gets_there(&mut world);
            world.does("parent", 2, vec![started(), finished()]);
            let told = world.told_from(100);
            let of_parent = |told: &[String]| {
                let mut told = told.iter();
                told.any(|it| it.starts_with("parent"))
            };
            assert!(!of_parent(&told), "{what}: {told:?}");
            assert!(!world.is_done("child"), "{what}");
            gets_out(&mut world);
            assert_eq!(world.told(1_000), [""; 0], "{what}");
            assert_eq!(world.told_from(1_010), ["parent finished"], "{what}");
        }
    }

    #[test]
    fn nothing_is_told_of_what_the_user_stops() {
        let mut world = World::new();
        world.thread("parent", None);
        world.thread("child", Some("parent"));
        world.thread("grandchild", Some("child"));
        world.does(
            "grandchild",
            1,
            vec![started(), runs(&[Command]), finished()],
        );
        world.does("child", 1, vec![started(), finished()]);
        world.does("parent", 1, vec![started(), finished()]);
        assert_eq!(world.told(100), [""; 0]);
        world.write("parent", |tx, id, profiles| {
            requests::stop(tx, id, profiles, at(100))
        });
        assert_eq!(world.told_from(100), [""; 0]);
        assert!(!world.is_done("child") && !world.is_done("grandchild"));

        // One that has only its own agents to stop.
        world.thread("t", None);
        world.does("t", 200, vec![started(), runs(&[Subagent]), finished()]);
        world.write("t", |tx, id, profiles| {
            requests::stop(tx, id, profiles, at(201))
        });
        assert_eq!(world.told_from(201), [""; 0]);
    }

    #[test]
    fn a_stop_that_has_nothing_to_stop_leaves_the_wait_alone() {
        let mut world = World::new();
        world.thread("t", None);
        world.does("t", 0, vec![started(), runs(&[Subagent]), finished()]);
        world.does("t", 1, vec![runs(&[])]);
        let refused = world.write("t", |tx, id, profiles| {
            requests::stop(tx, id, profiles, at(2))
        });
        assert!(matches!(refused, Outcome::Error(_)));
        assert_eq!(world.told_from(11), ["t finished"]);
    }

    #[test]
    fn a_turn_whose_agents_are_lost_with_the_process_failed() {
        let lose = |world: &World, end| {
            world.write("t", move |tx, id, profiles| {
                end_process(tx, id, end, profiles, at(5))
            });
        };
        // With automatic continue off, losing background Subagents emits ThreadFailed.
        for end in [
            ProcessEnd::Exited,
            ProcessEnd::HolderLost,
            // Steady ended these two itself, such as for a change of the profile.
            ProcessEnd::Replaced,
            ProcessEnd::Incompatible,
        ] {
            let mut world = World::with_settings("[threads]\ncontinue_after_interruption = false");
            world.thread("t", None);
            world.does("t", 0, vec![started(), runs(&[Subagent]), finished()]);
            lose(&world, end);
            assert_eq!(world.told_from(5), ["t failed"], "{end:?}");
        }

        // With automatic continue on, Steady resumes the Thread and suppresses a premature
        // ThreadFailed while forgetting the superseded Turn.
        for end in [
            ProcessEnd::Exited,
            ProcessEnd::HolderLost,
            ProcessEnd::Replaced,
            ProcessEnd::Incompatible,
        ] {
            let mut world = World::new();
            world.thread("t", None);
            world.does("t", 0, vec![started(), runs(&[Subagent]), finished()]);
            lose(&world, end);
            assert_eq!(world.told_from(5), [""; 0], "{end:?}");
            assert_eq!(world.turn_end("t"), TurnEnd::default(), "{end:?}");
        }

        // The agents had ended, so this Turn did finish.
        let mut world = World::new();
        world.thread("t", None);
        world.does("t", 0, vec![started(), runs(&[Subagent]), finished()]);
        world.does("t", 1, vec![runs(&[])]);
        lose(&world, ProcessEnd::Exited);
        assert_eq!(world.told(10), [""; 0]);
        assert_eq!(world.told(11), ["t finished"]);
    }

    #[test]
    fn a_task_whose_hold_is_lost_with_the_process_failed() {
        let lose = |world: &World, name: &str, end| {
            world.write(name, move |tx, id, profiles| {
                end_process(tx, id, end, profiles, at(5))
            });
        };

        // With automatic continue off, background commands and monitors hold a Delegated thread's
        // task, so losing them with the process fails the child instead of marking the task done.
        for (kind, end) in [
            (Command, ProcessEnd::HolderLost),
            (Command, ProcessEnd::Exited),
            (Command, ProcessEnd::Replaced),
            (Command, ProcessEnd::Incompatible),
            (Monitor, ProcessEnd::HolderLost),
            (Monitor, ProcessEnd::Exited),
        ] {
            let mut world = World::with_settings("[threads]\ncontinue_after_interruption = false");
            world.thread("parent", None);
            world.thread("child", Some("parent"));
            world.does("child", 0, vec![started(), runs(&[kind]), finished()]);
            world.does("parent", 0, vec![started(), finished()]);
            lose(&world, "child", end);
            let facts = world.take_facts();
            assert_eq!(
                facts,
                [NotificationFact::ThreadFailed {
                    thread_id: world.threads["child"].clone(),
                    reason: Some("The Harness ended while Background work still ran".to_owned()),
                    at: at(5),
                }],
                "{kind:?} / {end:?}"
            );
            assert!(!world.is_done("child"), "{kind:?} / {end:?}");
            assert_eq!(
                world.turn_end("child"),
                TurnEnd::default(),
                "{kind:?} / {end:?}"
            );
            // Parent releases after its grace wait.
            assert_eq!(world.told(5), [""; 0], "{kind:?} / {end:?}");
            assert_eq!(world.told(14), [""; 0], "{kind:?} / {end:?}");
            assert_eq!(world.told(15), ["parent finished"], "{kind:?} / {end:?}");
            assert!(!world.is_done("child"), "{kind:?} / {end:?}");
            // Because the task did not finish, a subsequent owner message does not flip for_owner.
            world.does("child", 20, vec![started(), finished()]);
            assert_eq!(world.told(30), [""; 0], "{kind:?} / {end:?}");
            assert!(world.is_done("child"), "{kind:?} / {end:?}");
        }

        // With automatic continue on, a Delegated child whose command or monitor is lost resumes
        // automatically, suppressing premature ThreadFailed and keeping the parent waiting until
        // the resumed child finishes.
        for (kind, end) in [
            (Command, ProcessEnd::HolderLost),
            (Monitor, ProcessEnd::Exited),
        ] {
            let mut world = World::new();
            world.thread("parent", None);
            world.thread("child", Some("parent"));
            world.does("child", 0, vec![started(), runs(&[kind]), finished()]);
            world.does("parent", 0, vec![started(), finished()]);
            lose(&world, "child", end);
            assert!(world.take_facts().is_empty(), "{kind:?} / {end:?}");
            assert!(!world.is_done("child"), "{kind:?} / {end:?}");
            assert_eq!(
                world.turn_end("child"),
                TurnEnd::default(),
                "{kind:?} / {end:?}"
            );
            // The resumed child is working again, so the parent keeps waiting.
            assert_eq!(world.told(15), [""; 0], "{kind:?} / {end:?}");
            // Once the resumed Turn echoes the recovery message and finishes, the child settles
            // after grace and releases parent.
            let accepted = world.write("child", |tx, id, _| {
                crate::database::outbox::accepted(tx, id)
            });
            assert_eq!(accepted.len(), 1, "{kind:?} / {end:?}");
            world.does(
                "child",
                20,
                vec![
                    started(),
                    EventKind::UserMessage {
                        command_id: Some(accepted[0].id.clone()),
                        content: Vec::new(),
                    },
                    finished(),
                ],
            );
            assert_eq!(world.told(30), [""; 0], "{kind:?} / {end:?}");
            assert!(world.is_done("child"), "{kind:?} / {end:?}");
            assert_eq!(world.told(40), ["parent finished"], "{kind:?} / {end:?}");
        }

        // An open non-blocking Harness request that held a task is also lost with the process.
        let mut world = World::new();
        world.thread("parent", None);
        world.thread("child", Some("parent"));
        world.does(
            "child",
            0,
            vec![started(), asks_without_waiting(), finished()],
        );
        world.does("parent", 0, vec![started(), finished()]);
        lose(&world, "child", ProcessEnd::HolderLost);
        let facts = world.take_facts();
        assert!(
            facts.iter().any(|fact| {
                matches!(
                    fact,
                    NotificationFact::ThreadFailed {
                        thread_id,
                        reason: Some(reason),
                        ..
                    } if thread_id == &world.threads["child"]
                        && reason == "The Harness ended while waiting for an answer"
                )
            }),
            "expected ThreadFailed for lost open request, got {facts:?}"
        );
        assert!(!world.is_done("child"));
        assert_eq!(world.turn_end("child"), TurnEnd::default());
        assert_eq!(world.told(5), [""; 0]);
        assert_eq!(world.told(15), ["parent finished"]);
        assert!(!world.is_done("child"));

        // If the child's command had already ended cleanly before the process exited, its grace
        // wait still finishes the task normally.
        let mut world = World::new();
        world.thread("parent", None);
        world.thread("child", Some("parent"));
        world.does("child", 0, vec![started(), runs(&[Command]), finished()]);
        world.does("parent", 0, vec![started(), finished()]);
        world.does("child", 1, vec![runs(&[])]);
        lose(&world, "child", ProcessEnd::Exited);
        assert_eq!(world.told(10), [""; 0]);
        assert!(!world.is_done("child"));
        assert_eq!(world.told(11), [""; 0]);
        assert!(world.is_done("child"));
        assert_eq!(world.told(21), ["parent finished"]);

        // On a non-delegated Thread, a command does not hold the Turn, so losing it does not fail
        // the Turn or leave stale agents_ended_at behind.
        let mut world = World::new();
        world.thread("t", None);
        world.does("t", 0, vec![started(), runs(&[Command]), finished()]);
        lose(&world, "t", ProcessEnd::Exited);
        assert_eq!(world.told(5), ["t finished"]);
        assert_eq!(world.turn_end("t"), TurnEnd::default());

        // Stopping a Thread whose process then ends leaves no stale agents_ended_at behind,
        // whether a completed Turn was held or an agent had already ended during an active Turn.
        let mut world = World::new();
        world.thread("stopped", None);
        world.does("stopped", 0, vec![started(), runs(&[Subagent]), finished()]);
        world.write("stopped", |tx, id, _| {
            harness_sessions::update_mapping(tx, id, MappingState::stop)
        });
        lose(&world, "stopped", ProcessEnd::Exited);
        assert_eq!(world.told_from(5), [""; 0]);
        assert_eq!(world.turn_end("stopped"), TurnEnd::default());

        world.thread("stopped_mid_turn", None);
        world.does("stopped_mid_turn", 0, vec![started(), runs(&[Subagent])]);
        world.does("stopped_mid_turn", 1, vec![runs(&[])]);
        assert!(world.turn_end("stopped_mid_turn").agents_ended_at.is_some());
        world.write("stopped_mid_turn", |tx, id, _| {
            harness_sessions::update_mapping(tx, id, MappingState::stop)
        });
        lose(&world, "stopped_mid_turn", ProcessEnd::Exited);
        assert_eq!(world.told_from(5), [""; 0]);
        assert_eq!(world.turn_end("stopped_mid_turn"), TurnEnd::default());
    }

    #[test]
    fn nothing_is_told_of_a_turn_that_ends_while_it_is_stopped() {
        let mut world = World::new();
        world.thread("t", None);
        world.does("t", 0, vec![started()]);
        world.write("t", |tx, id, _| {
            harness_sessions::update_mapping(tx, id, MappingState::stop)
        });
        world.does("t", 1, vec![finished()]);
        assert_eq!(world.told_from(1), [""; 0]);
    }

    #[test]
    fn an_automatic_archive_comes_after_the_end_is_told() {
        let mut world = World::new();
        world.thread("t", None);
        world.does("t", 0, vec![started(), runs(&[Subagent]), finished()]);
        world.does("t", 1, vec![runs(&[])]);
        let archive = |world: &World, secs| {
            world.write("t", move |tx, id, profiles| {
                lifecycle::request_step_archive(tx, id, profiles, at(secs))
            })
        };
        assert!(!archive(&world, 2));
        assert_eq!(world.told(11), ["t finished"]);
        assert!(archive(&world, 11));
        assert_eq!(world.told_from(11), [""; 0]);
    }

    #[test]
    fn nothing_is_told_of_a_turn_that_was_left_behind() {
        let archive = |tx: &mut WriteTx<'_>, id: &ThreadId, profiles: &Profiles| {
            lifecycle::archive(tx, id, profiles, at(2))
        };
        let fresh = |tx: &mut WriteTx<'_>, id: &ThreadId, profiles: &Profiles| {
            requests::start_fresh_session(tx, id, None, profiles, at(2))
        };
        let rewind = |tx: &mut WriteTx<'_>, id: &ThreadId, profiles: &Profiles| {
            let (_, items) = thread_log::snapshot(tx, id)?.unwrap();
            let is_start = |kind: &ItemKind| matches!(kind, ItemKind::TurnStarted { .. });
            let items = items.as_slice();
            let target = items.iter().find(|item| is_start(&item.kind)).unwrap();
            requests::rewind(
                tx,
                id,
                &target.id,
                RewindMode::ConversationOnly,
                profiles,
                at(2),
            )
        };
        type Leave = fn(&mut WriteTx<'_>, &ThreadId, &Profiles) -> rusqlite::Result<Outcome>;
        let ways: [(&str, Leave); 3] = [("archive", archive), ("fresh", fresh), ("rewind", rewind)];
        for (what, leave) in ways {
            let mut world = World::new();
            world.thread("t", None);
            world.does("t", 0, vec![started(), runs(&[Subagent]), finished()]);
            world.does("t", 1, vec![runs(&[])]);
            let left = world.write("t", leave);
            assert!(matches!(left, Outcome::Result(_)), "{what}: {left:?}");
            assert_eq!(world.told_from(2), [""; 0], "{what}");
        }
    }

    #[test]
    fn a_resume_at_reset_that_ends_at_once_is_not_the_owners_turn() {
        // The Harness reports the start of the resume's Turn and its end, or only its end.
        for events in [vec![started(), finished()], vec![finished()]] {
            let mut world = World::new();
            world.thread("parent", None);
            world.thread("child", Some("parent"));
            world.does("child", 0, vec![started(), finished()]);
            world.told_from(0);
            assert!(world.is_done("child"));
            world.write("child", |tx, id, _| {
                let mut mapping = harness_sessions::mapping(tx, id)?;
                let command = CommandId::new("probe");
                let item = ItemId::new("probe-item");
                let entry = MappedEntry {
                    turn_id: None,
                    body: EntryBody::Create {
                        item: Item {
                            id: item.clone(),
                            turn_id: None,
                            scope: None,
                            session_index: 0,
                            anchor: None,
                            origin: Origin::Live,
                            rewound_by: None,
                            resolution: None,
                            kind: ItemKind::UserMessage {
                                text: "Continue".to_owned(),
                                attachments: Vec::new(),
                                withdrawn: false,
                                sender: None,
                            },
                        },
                    },
                };
                mapping.begin_scheduled_resume(command, item, entry);
                harness_sessions::set_mapping(tx, id, &mapping)
            });
            world.does("child", 100, events);
            assert_eq!(world.told_from(100), [""; 0]);
        }
    }
}
