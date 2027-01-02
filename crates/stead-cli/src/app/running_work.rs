//! What runs for a Thread beside what is said in it: the Background work that its record reports,
//! and the Subagents that its log says are running. The line above the composer counts both, and
//! its list shows them and stops them one by one.

use stead_protocol::Timestamp;
use stead_protocol::request::{
    ErrorDetails, FreshSessionBackgroundWork, ProfileSwitchTiming, RequestBody, RequestError,
};
use stead_protocol::thread::{
    BackgroundWork, BackgroundWorkId, BackgroundWorkKind, BackgroundWorkReport,
};
use stead_protocol::thread_log::{Item, ItemId, ItemKind, SubagentId, ThreadId};

use super::index::{Activity, ThreadRecord};
use super::popup::Popup;
use super::subagent_view::STOP as STOP_SUBAGENT;
use super::{App, Effect, Focus, ThreadStatus, ViewState};
use crate::render::folding::{BlockId, Level, has_ended};
use crate::text::{counted, created_at, duration, one_line};

/// What the Harness's live capabilities let the user stop, by their names in `stead-harness`.
const STOP_WORK: &str = "stop_background_work";
const STOP_ENDS_WORK: &str = "stop_ends_background_work";
const FRESH_SESSION: &str = "fresh_session";
const STEER: &str = "steer";

/// The Background work that the Harness reports. None is also what one says that doesn't report it,
/// so it never means that nothing is running.
pub(crate) fn reported(record: &ThreadRecord) -> &[BackgroundWork] {
    match &record.background_work {
        BackgroundWorkReport::Reported { entries } => entries,
        BackgroundWorkReport::NotReported => &[],
    }
}

/// What says how much Background work runs, as it follows "idle": "2 running".
pub(crate) fn running_note(record: &ThreadRecord) -> Option<String> {
    let count = reported(record).len();
    (count > 0).then(|| format!("{count} running"))
}

/// Whether the agent of a Thread in this state is idle: also after a Turn that was interrupted,
/// which can leave Background work running.
fn is_at_rest(activity: Activity) -> bool {
    matches!(activity, Activity::Idle | Activity::Interrupted)
}

/// What follows the state of an idle Thread wherever that shows, while Background work runs for it.
pub(crate) fn idle_running(activity: Activity, record: &ThreadRecord) -> Option<String> {
    running_note(record).filter(|_| is_at_rest(activity))
}

/// Which entry of the list it is: its Background work, or else the Subagent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WorkKey {
    Subagent(SubagentId),
    Background(BackgroundWorkId),
}

/// One thing that runs for the open Thread.
#[derive(Clone, Debug)]
pub(crate) struct RunningWork {
    pub(crate) key: WorkKey,
    pub(crate) kind: BackgroundWorkKind,
    pub(crate) description: String,
    /// When it started, in milliseconds, if that is known.
    pub(crate) started_at: Option<i64>,
    /// Its entry in the Background work, if the Harness reports it there.
    work: Option<BackgroundWorkId>,
    /// The Subagent that it is, and the item that started it, if the log has that.
    subagent: Option<(SubagentId, ItemId)>,
}

impl RunningWork {
    /// Whether `key` names this entry. Either of its names does, since the two reports of a
    /// Subagent can arrive one after the other.
    pub(crate) fn is(&self, key: &WorkKey) -> bool {
        match key {
            WorkKey::Subagent(id) => self.subagent.as_ref().is_some_and(|(it, _)| it == id),
            WorkKey::Background(id) => self.work.as_ref() == Some(id),
        }
    }
}

/// The list of what runs for a Thread, while it is open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorkList {
    thread_id: ThreadId,
    /// The entry that is selected. It stays that one while the list changes, and none is once it
    /// has ended, so that no key acts on another in its place.
    selected: Option<WorkKey>,
    /// The entry that shows its whole description.
    pub(crate) expanded: Option<WorkKey>,
}

impl WorkList {
    /// The place of the selected entry among `entries`, if it is still there.
    pub(crate) fn selected_in(&self, entries: &[RunningWork]) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        entries.iter().position(|entry| entry.is(selected))
    }
}

/// The question before something that would stop the Background work: what runs, and what can be
/// done, each with the request that does it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorkQuestion {
    thread_id: ThreadId,
    pub(crate) title: &'static str,
    pub(crate) work: Vec<BackgroundWork>,
    pub(crate) choices: Vec<(&'static str, RequestBody)>,
    /// The place of the choice that is selected.
    pub(crate) at: usize,
}

/// The question to ask where `refused` would have stopped this Background work.
fn question_for(
    refused: &RequestBody,
    record: &ThreadRecord,
    work: &[BackgroundWork],
) -> Option<WorkQuestion> {
    let (title, thread_id, choices) = match refused {
        RequestBody::ThreadSetOptions {
            thread_id, options, ..
        } => {
            let switch = |timing| RequestBody::ThreadSetOptions {
                thread_id: thread_id.clone(),
                options: options.clone(),
                on_background_work: Some(timing),
            };
            let choices = vec![
                ("Switch now", switch(ProfileSwitchTiming::Now)),
                (
                    "Switch when it finishes",
                    switch(ProfileSwitchTiming::WhenFinished),
                ),
            ];
            ("Switch the Harness profile?", thread_id, choices)
        }
        RequestBody::ThreadFreshSession { thread_id, .. } => {
            let fresh = |choice| RequestBody::ThreadFreshSession {
                thread_id: thread_id.clone(),
                on_background_work: Some(choice),
            };
            let mut choices = vec![("Stop the work", fresh(FreshSessionBackgroundWork::Stop))];
            // Keeping it takes the Harness's own command.
            if record.lists_capability(FRESH_SESSION) {
                choices.push(("Keep it running", fresh(FreshSessionBackgroundWork::Keep)));
            }
            ("Start a Fresh session?", thread_id, choices)
        }
        _ => return None,
    };
    Some(WorkQuestion {
        thread_id: thread_id.clone(),
        title,
        work: work.to_vec(),
        choices,
        at: 0,
    })
}

/// How many there are of each kind, such as "2 agents running" or "1 agent, 1 command running".
pub(crate) fn summary(entries: &[RunningWork]) -> Option<String> {
    let count = |kind| entries.iter().filter(|entry| entry.kind == kind).count();
    let agents = count(BackgroundWorkKind::Subagent);
    let commands = count(BackgroundWorkKind::Command);
    let monitors = count(BackgroundWorkKind::Monitor);
    let others = entries.len() - agents - commands - monitors;
    let named = [
        (agents, "agent"),
        (commands, "command"),
        (monitors, "monitor"),
    ];
    let named = named.into_iter().filter(|(count, _)| *count > 0);
    let mut parts: Vec<_> = named.map(|(count, noun)| counted(count, noun)).collect();
    if others > 0 {
        parts.push(format!("{others} other"));
    }
    (!parts.is_empty()).then(|| format!("{} running", parts.join(", ")))
}

/// What runs for a Thread with this record and these items of its log: its Background work, and
/// then the Subagents that the log says are running and that no entry of the work stands for.
fn running(record: &ThreadRecord, items: &[Item]) -> Vec<RunningWork> {
    let mut subagents: Vec<_> = items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::SubagentStarted {
                subagent_id,
                description,
                harness_ids,
                status,
                ..
            } if item.rewound_by.is_none() && !has_ended(*status) => {
                Some((item, subagent_id, description, harness_ids))
            }
            _ => None,
        })
        .collect();
    let started = |id: &ItemId| created_at(id.as_str()).map(|at| at.unix_millis());
    let mut entries: Vec<_> = reported(record)
        .iter()
        .map(|work| {
            // Steady names a Claude Subagent by the call that started it, and its Background work
            // by Claude's task id, and then only the description ties the two together.
            let is_subagent = work.kind == BackgroundWorkKind::Subagent;
            let at = is_subagent.then_some(()).and_then(|()| {
                let named = subagents.iter().position(|(_, _, _, ids)| {
                    ids.iter().any(|id| id.as_str() == work.id.as_str())
                });
                named.or_else(|| {
                    let mut all = subagents.iter();
                    all.position(|(_, _, it, _)| **it == work.description)
                })
            });
            let subagent = at.map(|at| subagents.remove(at));
            let item_started = subagent.and_then(|(item, ..)| started(&item.id));
            let subagent = subagent.map(|(item, id, ..)| (id.clone(), item.id.clone()));
            let reported_start = work.started_at.map(|at| at.unix_millis());
            RunningWork {
                key: WorkKey::Background(work.id.clone()),
                kind: work.kind,
                description: work.description.clone(),
                started_at: reported_start.or(item_started),
                work: Some(work.id.clone()),
                subagent,
            }
        })
        .collect();
    entries.extend(
        subagents
            .into_iter()
            .map(|(item, id, description, _)| RunningWork {
                key: WorkKey::Subagent(id.clone()),
                kind: BackgroundWorkKind::Subagent,
                description: description.clone(),
                started_at: started(&item.id),
                work: None,
                subagent: Some((id.clone(), item.id.clone())),
            }),
    );
    entries
}

/// How many of the Subagents that run aren't in the Background work.
pub(super) fn subagents_in_turn(record: &ThreadRecord, items: &[Item]) -> usize {
    let running = running(record, items);
    running.iter().filter(|it| it.work.is_none()).count()
}

impl ViewState<'_> {
    /// What runs for the open Thread.
    pub(crate) fn running_work(&self) -> Vec<RunningWork> {
        let record = self.open_thread_record();
        record.map_or_else(Vec::new, |(_, record)| {
            running(record, self.items.as_slice())
        })
    }

    /// The open Thread, if the status line says that it is idle and counts Background work,
    /// which Stop would end, and that hasn't been asked for yet.
    pub(crate) fn thread_to_stop(&self) -> Option<&ThreadId> {
        let (thread_id, record) = self.open_thread_record()?;
        let is_asked = self.unanswered.values().any(
            |body| matches!(body, RequestBody::ThreadStop { thread_id: it } if it == thread_id),
        );
        // On a terminal Tab, nothing says what would stop.
        let is_idle = self.status == ThreadStatus::Idle && self.tab_id().is_none();
        (is_idle && !is_asked && !reported(record).is_empty()).then_some(thread_id)
    }

    /// Whether the running times in the open list show differently from `now` on.
    pub(crate) fn running_times_change(&self, now: Timestamp) -> bool {
        let (Some(Popup::RunningWork(_)), Some(before)) = (self.popup, self.now) else {
            return false;
        };
        let shown = |at: Timestamp, started: i64| duration(at.unix_millis() - started);
        let mut started = self
            .running_work()
            .into_iter()
            .filter_map(|it| it.started_at);
        started.any(|started| shown(before, started) != shown(now, started))
    }

    /// Whether stopping a running Turn of the open Thread's also ends its Background work.
    pub(crate) fn stop_ends_background_work(&self) -> bool {
        let record = self.open_thread_record();
        record.is_some_and(|(_, record)| record.lists_capability(STOP_ENDS_WORK))
    }

    /// What asks Steady to stop `entry`, if the live capabilities allow it.
    pub(crate) fn stop_request(&self, entry: &RunningWork) -> Option<RequestBody> {
        let (thread_id, record) = self.open_thread_record()?;
        let can = |capability| record.lists_capability(capability);
        let thread_id = thread_id.clone();
        match (&entry.work, &entry.subagent) {
            (Some(work_id), _) if can(STOP_WORK) => Some(RequestBody::BackgroundWorkStop {
                thread_id,
                work_id: work_id.clone(),
            }),
            (_, Some((subagent_id, _))) if can(STOP_SUBAGENT) => Some(RequestBody::SubagentStop {
                thread_id,
                subagent_id: subagent_id.clone(),
            }),
            _ => None,
        }
    }
}

impl App {
    /// `prefix g`, or a click on the count: opens the list of what runs for the open Thread.
    pub(super) fn open_running_work(&mut self) {
        let Some(thread_id) = self.require_open_thread() else {
            return;
        };
        let view = self.view();
        let entries = view.running_work();
        let Some(first) = entries.first().map(|entry| entry.key.clone()) else {
            let is_reported = view.open_thread_record().is_some_and(|(_, record)| {
                matches!(
                    record.background_work,
                    BackgroundWorkReport::Reported { .. }
                )
            });
            self.inform(
                if is_reported {
                    "Nothing is running"
                } else {
                    // Something may be.
                    "No running work is reported"
                }
                .to_owned(),
            );
            return;
        };
        self.open_popup(Popup::RunningWork(WorkList {
            thread_id,
            selected: Some(first),
            expanded: None,
        }));
    }

    /// Asks what to do, where Steady refused `body` because it would stop the Background work of
    /// the open Thread.
    pub(super) fn ask_about_work(&mut self, body: &RequestBody, error: &RequestError) -> bool {
        let Some(ErrorDetails::BackgroundWorkRunning { background_work }) = &error.details else {
            return false;
        };
        // The Thread options are where a switch is asked from.
        let is_free = matches!(self.popup, None | Some(Popup::ThreadOptions(_)));
        let view = self.view();
        let question = view.open_thread_record().and_then(|(open, record)| {
            let question = question_for(body, record, background_work)?;
            (question.thread_id == *open).then_some(question)
        });
        let Some(question) = question.filter(|_| is_free && !self.is_covered()) else {
            return false;
        };
        self.open_popup(Popup::WorkQuestion(Box::new(question)));
        true
    }

    /// Asks Steady for what was chosen in the question.
    pub(super) fn answer_work_question(&mut self) -> Vec<Effect> {
        let popup = self.popup.take();
        self.close_popup();
        let Some(Popup::WorkQuestion(mut question)) = popup else {
            return Vec::new();
        };
        if self.view().open_thread() != Some(&question.thread_id)
            || question.at >= question.choices.len()
        {
            return Vec::new();
        }
        let (_, body) = question.choices.swap_remove(question.at);
        vec![Effect::Request(body)]
    }

    /// Selects the choice at this place of the question, and takes it.
    pub(super) fn choose_work_answer(&mut self, at: usize) -> Vec<Effect> {
        if let Some(Popup::WorkQuestion(question)) = &mut self.popup {
            question.at = at;
        }
        self.answer_work_question()
    }

    /// The selected entry of the open list, if the list is the open Thread's and has one.
    fn selected_work(&self) -> Option<RunningWork> {
        let Some(Popup::RunningWork(list)) = &self.popup else {
            return None;
        };
        if self.view().open_thread() != Some(&list.thread_id) {
            return None;
        }
        let mut entries = self.view().running_work();
        let at = list.selected_in(&entries)?;
        Some(entries.swap_remove(at))
    }

    /// Selects the entry that is this many places further down the list.
    pub(super) fn move_in_work_list(&mut self, by: isize) {
        let entries = self.view().running_work();
        let Some(Popup::RunningWork(list)) = &mut self.popup else {
            return;
        };
        let last = entries.len().saturating_sub(1);
        // With the selected one gone, a move starts over at the end it comes from.
        let at = match list.selected_in(&entries) {
            Some(at) => at.saturating_add_signed(by).min(last),
            None if by > 0 => 0,
            None => last,
        };
        list.selected = entries.get(at).map(|entry| entry.key.clone());
    }

    /// Selects the entry at this place of the list, and opens it.
    pub(super) fn choose_work(&mut self, at: usize) -> Vec<Effect> {
        let entries = self.view().running_work();
        if let Some(Popup::RunningWork(list)) = &mut self.popup {
            list.selected = entries.get(at).map(|entry| entry.key.clone());
        }
        self.open_work();
        Vec::new()
    }

    /// `Enter`: a Subagent opens in its View, and anything else shows all of what it is.
    pub(super) fn open_work(&mut self) {
        let Some(entry) = self.selected_work() else {
            return self.say_work_has_ended();
        };
        let Some((_, item)) = entry.subagent else {
            if let Some(Popup::RunningWork(list)) = &mut self.popup {
                let is_open = list.expanded.as_ref().is_some_and(|key| entry.is(key));
                list.expanded = (!is_open).then_some(entry.key);
            }
            return;
        };
        self.close_popup();
        self.open_tab(None);
        self.set_focus(Focus::Conversation);
        if self.view().subagent != Some(&item) {
            let level = Level::Item;
            self.open_subagent(BlockId { level, item });
        }
    }

    /// Stop: interrupts the running Turn, or else ends the Background work of the idle Thread.
    pub(super) fn stop_turn_or_work(&mut self) -> Option<Effect> {
        self.interrupt().or_else(|| self.stop_all_work())
    }

    /// Ends everything that an idle Thread still runs.
    pub(super) fn stop_all_work(&mut self) -> Option<Effect> {
        let thread_id = self.view().thread_to_stop()?.clone();
        let record = self.index.thread(&thread_id);
        // Stop also cancels the resume that a usage limit waits for.
        let waits = record.is_some_and(|record| record.state == Activity::WaitingForReset);
        let told = if waits {
            "Stopping the Background work and the scheduled resume"
        } else {
            "Stopping the Background work"
        };
        self.inform(told.to_owned());
        Some(Effect::Request(RequestBody::ThreadStop { thread_id }))
    }

    fn say_work_has_ended(&mut self) {
        self.inform("That one is no longer running".to_owned());
    }

    /// Says what else ends where `effects` interrupt the open Thread's Turn.
    pub(super) fn say_what_interrupting_ends(&mut self, effects: &[Effect]) {
        let view = self.view();
        if view.status != ThreadStatus::Working || !view.stop_ends_background_work() {
            return;
        }
        let record = view.open_thread_record();
        let steers = record.is_some_and(|(_, record)| record.lists_capability(STEER));
        let interrupts = effects.iter().any(|effect| match effect {
            Effect::Request(
                RequestBody::ThreadInterrupt { .. } | RequestBody::ThreadInterruptAndSend { .. },
            ) => true,
            // It steers where the Harness can.
            Effect::Request(RequestBody::ThreadQueueSendNow { .. }) => !steers,
            _ => false,
        });
        if interrupts {
            self.inform("Interrupting: its Background work ends with it".to_owned());
        }
    }

    /// `x`: stops the selected entry, where the live capabilities allow it.
    pub(super) fn stop_work(&mut self) -> Vec<Effect> {
        let Some(entry) = self.selected_work() else {
            self.say_work_has_ended();
            return Vec::new();
        };
        let Some(body) = self.view().stop_request(&entry) else {
            self.inform("This can't be stopped by itself".to_owned());
            return Vec::new();
        };
        self.inform(format!("Stopping: {}", one_line(&entry.description)));
        vec![Effect::Request(body)]
    }
}
