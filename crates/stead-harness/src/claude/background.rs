//! Claude's Background work, and why a Turn starts.
//!
//! Claude says which Turns finished work started only on their `result`, with an `origin`. What
//! comes before a Turn tells it from the start: its `init` names the messages it takes, a
//! scheduled wake-up is announced by a `command_lifecycle` with a `wakeup_source`, and work that
//! ended has had its `task_notification`.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{ClaudeAdapter, ControlRequest, wire};
use crate::event::{
    BackgroundWork, BackgroundWorkId, BackgroundWorkKind, BackgroundWorkReport, EventKind,
    ToolCallId, TurnCause,
};
use crate::time::Timestamp;

/// The tool that starts a monitor.
pub(super) const MONITOR_TOOL: &str = "Monitor";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Background {
    /// What runs, as last reported. `None` before the first report, as in the state that an older
    /// Steady saved.
    entries: Option<Vec<BackgroundWork>>,
    /// The entries that the Monitor tool started, which Claude lists as commands.
    monitors: BTreeSet<BackgroundWorkId>,
    /// The entries that ended without Claude having told the model yet.
    ended: Vec<EndedWork>,
    /// The scheduled wake-ups that Claude has announced and whose Turn may be still to start, by
    /// uuid.
    wake_ups: BTreeSet<String>,
    /// Why the Turn starts that the latest `init` began.
    next_cause: Option<TurnCause>,
    /// Whether an interrupt spares the background Subagents, because the process was told that Stead
    /// can stop each by itself. One that an older Steady launched wasn't.
    is_spared_by_interrupts: bool,
    /// The Subagents that ran when Claude answered an interrupt that kills them.
    interrupted: BTreeSet<BackgroundWorkId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EndedWork {
    work: BackgroundWork,
    /// Names this run of the task in Claude's note to the model.
    run_id: Option<String>,
}

impl Background {
    /// The Background work of a new process, which an interrupt spares.
    pub(super) fn spared_by_interrupts() -> Self {
        Self {
            is_spared_by_interrupts: true,
            ..Self::default()
        }
    }

    fn finished_cause(&self) -> TurnCause {
        TurnCause::BackgroundWork {
            finished: self.ended.iter().map(|ended| ended.work.clone()).collect(),
        }
    }

    /// Why Claude starts a Turn now that takes no message.
    fn own_cause(&self) -> TurnCause {
        let reports_while_running = self.entries.as_ref().is_some_and(|work| {
            work.iter().any(|entry| {
                matches!(
                    entry.kind,
                    BackgroundWorkKind::Monitor | BackgroundWorkKind::Other
                )
            })
        });
        if !self.wake_ups.is_empty() || (self.ended.is_empty() && !reports_while_running) {
            return TurnCause::Harness;
        }
        // If none has ended, one that still runs had something to report.
        self.finished_cause()
    }

    /// Whether any announced scheduled wake-up is still pending its Turn.
    pub(super) fn has_wake_ups(&self) -> bool {
        !self.wake_ups.is_empty()
    }

    /// Notes that Claude announced a scheduled wake-up.
    pub(super) fn announce_wake_up(&mut self, uuid: String) {
        self.wake_ups.insert(uuid);
    }

    /// Notes that Claude is done with a message, which may be a scheduled wake-up: a running Turn
    /// took it, or it was cancelled.
    pub(super) fn end_wake_up(&mut self, uuid: &str) -> bool {
        self.wake_ups.remove(uuid)
    }

    /// Notes that an `init` begins a Turn, unless an empty `result` follows. Work that ends from
    /// now on isn't what started it.
    pub(super) fn begin_turn(&mut self, takes_messages: bool) {
        self.next_cause = Some(if takes_messages {
            TurnCause::Message
        } else {
            self.own_cause()
        });
    }

    /// Discards the cause staged for an `init` that ended in an empty `result` with no Turn.
    pub(super) fn discard_empty_turn(&mut self) {
        self.next_cause = None;
    }

    /// Refines the Turn's cause from its `result` when no earlier activity started the Turn.
    pub(super) fn refine_from_result(&mut self, result: &wire::TurnResult) {
        if result.is_from_task() {
            if !matches!(self.next_cause, Some(TurnCause::BackgroundWork { .. })) {
                self.next_cause = Some(self.finished_cause());
            }
        } else if self.next_cause != Some(TurnCause::Message) {
            self.next_cause = Some(TurnCause::Harness);
        }
    }

    /// Why the Turn starts that Claude now shows activity of.
    pub(super) fn turn_cause(&mut self) -> TurnCause {
        let cause = self.next_cause.take().unwrap_or_else(|| self.own_cause());
        if cause == TurnCause::Harness {
            self.wake_ups.clear();
        }
        if let TurnCause::BackgroundWork { finished } = &cause {
            self.ended.retain(|ended| !finished.contains(&ended.work));
        }
        cause
    }

    /// Notes that Claude answered an interrupt. It may say only afterwards that a Subagent it
    /// killed has stopped.
    pub(super) fn note_interrupt(&mut self) {
        if self.is_spared_by_interrupts {
            return;
        }
        let subagents = self
            .entries
            .iter()
            .flatten()
            .filter(|work| work.kind == BackgroundWorkKind::Subagent);
        self.interrupted
            .extend(subagents.map(|work| work.id.clone()));
    }

    /// Notes that the user explicitly stopped `id`, so its stop isn't from an earlier interrupt.
    pub(super) fn forget_interrupted(&mut self, id: &BackgroundWorkId) {
        self.interrupted.remove(id);
    }

    /// Notes that Claude told the model about the end of the task run `run_id` during a Turn, so
    /// it starts none of its own.
    pub(super) fn forget_ended(&mut self, run_id: &str) {
        self.ended
            .retain(|ended| ended.run_id.as_deref() != Some(run_id));
    }

    /// Notes that a task ended, which comes before the list without it.
    pub(super) fn end_task(&mut self, task: &wire::TaskNotification, is_interrupting: bool) {
        let id = BackgroundWorkId::new(task.task_id.as_str());
        let was_interrupted = self.interrupted.remove(&id);
        let mut entries = self.entries.iter().flatten();
        let Some(work) = entries.find(|work| work.id == id) else {
            return;
        };
        // Claude starts no Turn for a command or monitor that was stopped, or for a Subagent that
        // an interrupt killed; it does for a Subagent stopped on its own.
        let is_quiet = task.status == "stopped"
            && (is_interrupting && !self.is_spared_by_interrupts
                || was_interrupted
                || matches!(
                    work.kind,
                    BackgroundWorkKind::Command | BackgroundWorkKind::Monitor
                ));
        if !is_quiet && !task.owned_by_subagent {
            self.ended.push(EndedWork {
                work: work.clone(),
                run_id: task.run_id.clone(),
            });
        }
    }
}

impl ClaudeAdapter {
    /// Reports the Background work of a new process, which is none.
    pub(super) fn report_initial_background(&mut self) {
        // A list that Claude has already sent stands.
        if self.background.entries.is_none() {
            self.report_background(Vec::new());
        }
    }

    pub(super) fn replace_background(&mut self, tasks: Vec<wire::BackgroundTask>) {
        let tasks = tasks.into_iter().filter(|task| !task.ambient);
        let entries: Vec<BackgroundWork> = tasks
            .map(|task| {
                let id = BackgroundWorkId::new(task.task_id);
                let kind = match task.task_type.as_str() {
                    "local_bash" if self.background.monitors.contains(&id) => {
                        BackgroundWorkKind::Monitor
                    }
                    "local_bash" => BackgroundWorkKind::Command,
                    "monitor_mcp" | "monitor_ws" => BackgroundWorkKind::Monitor,
                    "local_agent" => BackgroundWorkKind::Subagent,
                    _ => BackgroundWorkKind::Other,
                };
                BackgroundWork {
                    id,
                    kind,
                    description: task.description,
                    started_at: task.start_time.map(Timestamp::from_unix_millis),
                }
            })
            .collect();
        self.background
            .monitors
            .retain(|id| entries.iter().any(|work| work.id == *id));
        self.background
            .interrupted
            .retain(|id| entries.iter().any(|work| work.id == *id));
        self.report_background(entries);
    }

    /// Notes which tool call started a task. Claude says so after it lists the task, so a monitor
    /// is reported as a command first.
    pub(super) fn recognize_monitor(&mut self, task: &wire::TaskStarted) {
        let call_id = task.tool_use_id.as_deref().map(ToolCallId::new);
        let mut calls = self.open_calls.iter();
        if !calls.any(|call| call.is_monitor && Some(&call.call_id) == call_id.as_ref()) {
            return;
        }
        let id = BackgroundWorkId::new(task.task_id.as_str());
        let mut entries = self.background.entries.clone().unwrap_or_default();
        if let Some(work) = entries.iter_mut().find(|work| work.id == id) {
            work.kind = BackgroundWorkKind::Monitor;
            self.report_background(entries);
        }
        self.background.monitors.insert(id);
    }

    /// Reports the Background work, unless it is what was reported last.
    fn report_background(&mut self, entries: Vec<BackgroundWork>) {
        if self.background.entries.as_ref() != Some(&entries) {
            self.background.entries = Some(entries.clone());
            let report = BackgroundWorkReport::Reported { entries };
            self.emit(None, None, EventKind::BackgroundWorkChanged { report });
        }
    }

    /// The bytes that stop one entry.
    pub(super) fn stop_background_work(
        &mut self,
        id: &BackgroundWorkId,
    ) -> Result<Vec<u8>, String> {
        let mut entries = self.background.entries.iter().flatten();
        if !entries.any(|work| work.id == *id) {
            return Err("That Background work isn't running".to_owned());
        }
        self.background.forget_interrupted(id);
        Ok(self.control_request(ControlRequest::StopTask, json!({"task_id": id})))
    }
}
