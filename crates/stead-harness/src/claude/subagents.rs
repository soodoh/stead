//! Claude's Subagents, which it tracks as tasks.
//!
//! A Subagent's messages name the tool call that started it as their parent, which is its
//! scope. `task_started` and `task_notification` mark its start and end.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{ClaudeAdapter, ControlRequest, wire};
use crate::event::{BackgroundWorkId, EventKind, SubagentOutcome, SubagentScope, ToolCallId};

/// The task type of a Subagent. Claude's other tasks, such as background commands, are none.
const AGENT_TASK: &str = "local_agent";

/// Every Subagent this process started, by task id.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Subagents(BTreeMap<String, Subagent>);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Subagent {
    scope: SubagentScope,
    /// The scope that started it.
    parent: Option<SubagentScope>,
    /// The latest tool call that started it.
    call_id: ToolCallId,
    running: bool,
}

impl ClaudeAdapter {
    pub(super) fn start_subagent(&mut self, task: wire::TaskStarted) {
        if task.ambient || task.task_type.as_deref() != Some(AGENT_TASK) {
            return;
        }
        let Some(tool_use_id) = task.tool_use_id else {
            return;
        };
        let call_id = ToolCallId::new(tool_use_id);
        let parent = self
            .open_calls
            .iter()
            .find(|call| call.call_id == call_id)
            .and_then(|call| call.scope.clone());
        // A Subagent that is started again keeps the scope its messages carry.
        let subagent = self
            .subagents
            .0
            .entry(task.task_id)
            .or_insert_with(|| Subagent {
                scope: SubagentScope::new(call_id.as_str()),
                parent: None,
                call_id: call_id.clone(),
                running: false,
            });
        subagent.parent.clone_from(&parent);
        subagent.call_id = call_id.clone();
        subagent.running = true;
        let started = EventKind::SubagentStarted {
            subagent: subagent.scope.clone(),
            call_id: Some(call_id),
            description: task.description,
            agent_type: task.subagent_type,
            prompt: task.prompt,
        };
        self.emit(parent.as_ref(), None, started);
    }

    pub(super) fn finish_subagent(&mut self, task: wire::TaskNotification) {
        let Some(subagent) = self
            .subagents
            .0
            .get_mut(&task.task_id)
            .filter(|subagent| subagent.running)
        else {
            return;
        };
        subagent.running = false;
        let (parent, scope) = (subagent.parent.clone(), subagent.scope.clone());
        // Without a report, the summary only repeats the description.
        let is_report = task.summary_is_report || !task.report_message_uuids.is_empty();
        let (outcome, result) = match task.status.as_str() {
            "completed" => (
                SubagentOutcome::Completed,
                is_report.then_some(task.summary),
            ),
            "stopped" => (SubagentOutcome::Stopped, None),
            _ => {
                let error = Some(task.summary).filter(|summary| !summary.is_empty());
                let error = error.unwrap_or(task.status);
                (SubagentOutcome::Failed { error }, None)
            }
        };
        let finished = EventKind::SubagentFinished {
            subagent: scope,
            outcome,
            result,
        };
        self.emit(parent.as_ref(), None, finished);
    }

    /// Fails the Subagents still running, which will never report.
    pub(super) fn fail_subagents(&mut self) {
        let mut ended = Vec::new();
        for subagent in self.subagents.0.values_mut() {
            if std::mem::take(&mut subagent.running) {
                ended.push((subagent.parent.clone(), subagent.scope.clone()));
            }
        }
        for (parent, scope) in ended {
            let error = "Claude's output ended before the Subagent finished".to_owned();
            let finished = EventKind::SubagentFinished {
                subagent: scope,
                outcome: SubagentOutcome::Failed { error },
                result: None,
            };
            self.emit(parent.as_ref(), None, finished);
        }
    }

    /// The scope of the Subagent with task id `task_id`, if this process started it.
    pub(super) fn subagent_scope(&self, task_id: &str) -> Option<SubagentScope> {
        self.subagents
            .0
            .get(task_id)
            .map(|subagent| subagent.scope.clone())
    }

    /// The scope of a message with these ids. The task's own comes first: after a restart, a
    /// Subagent that was started again is only known by the call that did so.
    pub(super) fn scope_of(
        &self,
        agent_id: Option<&str>,
        parent_tool_use_id: Option<String>,
    ) -> Option<SubagentScope> {
        let parent_tool_use_id = parent_tool_use_id?;
        Some(
            agent_id
                .and_then(|id| self.subagent_scope(id))
                .unwrap_or_else(|| SubagentScope::new(parent_tool_use_id)),
        )
    }

    /// The entry that a Subagent has in the Background work, which its task id names.
    pub(super) fn subagent_work(&self, scope: &SubagentScope) -> BackgroundWorkId {
        let task_id = self.running_subagent(scope).map(|(task_id, _)| task_id);
        BackgroundWorkId::new(task_id.unwrap_or(scope.as_str()))
    }

    /// The bytes that stop a Subagent.
    pub(super) fn stop_subagent(&mut self, scope: &SubagentScope) -> Result<Vec<u8>, String> {
        let task_id = self.running_subagent(scope)?.0.to_owned();
        self.background
            .forget_interrupted(&BackgroundWorkId::new(task_id.as_str()));
        let fields = json!({"task_id": task_id});
        Ok(self.control_request(ControlRequest::StopTask, fields))
    }

    /// The bytes that move a Subagent to the background.
    pub(super) fn background_subagent(&mut self, scope: &SubagentScope) -> Result<Vec<u8>, String> {
        let (_, call_id) = self.running_subagent(scope)?;
        let fields = json!({"tool_use_id": call_id});
        Ok(self.control_request(ControlRequest::BackgroundTasks, fields))
    }

    /// The task id and latest call of the Subagent running in `scope`.
    fn running_subagent(&self, scope: &SubagentScope) -> Result<(&str, &ToolCallId), String> {
        self.subagents
            .0
            .iter()
            .find(|(_, subagent)| subagent.running && subagent.scope == *scope)
            .map(|(task_id, subagent)| (task_id.as_str(), &subagent.call_id))
            .ok_or_else(|| "That Subagent isn't running".to_owned())
    }
}
