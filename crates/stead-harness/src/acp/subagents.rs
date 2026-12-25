//! The child sessions that an agent delegates work to, which are its Subagents.
//!
//! A child works like any session, and its session id is the scope of its events. It starts
//! when it works, not when it is announced, and starts again when it is given more work.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::plans::Plans;
use super::transcript::Transcript;
use super::wire::{Background, Patch};
use crate::event::{Event, EventKind, SubagentOutcome, SubagentScope, ToolCallId, TurnOutcome};

/// What one `subagent_update` says.
pub(super) struct SubagentPatch {
    pub(super) subagent: SubagentScope,
    pub(super) title: Patch<String>,
    pub(super) description: Patch<String>,
    pub(super) can_cancel: Patch<bool>,
    /// What it does now, or `None` when the update doesn't say.
    pub(super) activity: Option<Activity>,
}

pub(super) struct Activity {
    /// How its work ended, or `None` while it works.
    pub(super) outcome: Option<TurnOutcome>,
    /// What goes on beside its own work, or `None` when the agent doesn't say.
    pub(super) background: Option<Background>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Subagents {
    children: BTreeMap<SubagentScope, Child>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Child {
    /// The Subagent that it is a child of, or `None` for the session itself.
    parent: Option<SubagentScope>,
    title: Option<String>,
    description: Option<String>,
    can_cancel: bool,
    is_running: bool,
    /// Whether the agent says when it works, so that nothing else has to tell.
    reports_activity: bool,
    /// What goes on beside its own work, or `None` when the agent doesn't say.
    background: Option<Background>,
    transcript: Transcript,
    plans: Plans,
}

impl Subagents {
    /// Takes what an update says about a child, except for what it does. The first one makes it
    /// a child of `parent`.
    pub(super) fn update(&mut self, parent: Option<&SubagentScope>, patch: SubagentPatch) {
        let children = &mut self.children;
        let child = children.entry(patch.subagent).or_insert_with(|| Child {
            parent: parent.cloned(),
            ..Child::default()
        });
        if let Some(title) = patch.title {
            child.title = title;
        }
        if let Some(description) = patch.description {
            child.description = description;
        }
        if let Some(can_cancel) = patch.can_cancel {
            child.can_cancel = can_cancel.unwrap_or_default();
        }
    }

    pub(super) fn contains(&self, subagent: &SubagentScope) -> bool {
        self.children.contains_key(subagent)
    }

    pub(super) fn is_running(&self, subagent: &SubagentScope) -> bool {
        let child = self.children.get(subagent);
        child.is_some_and(|child| child.is_running)
    }

    pub(super) fn can_cancel(&self, subagent: &SubagentScope) -> bool {
        let child = self.children.get(subagent);
        child.is_some_and(|child| child.can_cancel)
    }

    /// Whether the agent lets any child be cancelled.
    pub(super) fn can_cancel_any(&self) -> bool {
        self.children.values().any(|child| child.can_cancel)
    }

    /// A short description of a child, in the words of its parent.
    pub(super) fn describe(&self, subagent: &SubagentScope) -> String {
        let child = self.children.get(subagent);
        let texts = child.map(|child| [&child.title, &child.description]);
        let mut texts = texts.into_iter().flatten().flatten();
        let text = texts.find(|text| !text.is_empty());
        text.map_or_else(|| "Subagent".to_owned(), Clone::clone)
    }

    /// Whether a call of a child's, or a terminal, goes on beside the child's own work.
    pub(super) fn is_in_background(
        &self,
        subagent: &SubagentScope,
        call_id: Option<&ToolCallId>,
        terminal_id: Option<&str>,
    ) -> bool {
        self.children.get(subagent).is_some_and(|child| {
            let background = child.background.as_ref();
            child
                .transcript
                .is_in_background(call_id, terminal_id, background)
        })
    }

    pub(super) fn transcript(&mut self, subagent: &SubagentScope) -> Option<&mut Transcript> {
        let child = self.children.get_mut(subagent);
        child.map(|child| &mut child.transcript)
    }

    pub(super) fn plans(&mut self, subagent: &SubagentScope) -> Option<&mut Plans> {
        let child = self.children.get_mut(subagent);
        child.map(|child| &mut child.plans)
    }

    /// Whether a child starts by doing something. It doesn't if its agent says when it works,
    /// because what it started earlier can go on after its work ended.
    pub(super) fn infers_start(&self, subagent: &SubagentScope) -> bool {
        let child = self.children.get(subagent);
        child.is_some_and(|child| !child.reports_activity && !child.is_running)
    }

    /// Takes what the agent says that a child does. It says so more than once, in the updates of
    /// the child and of its parent. Returns whether the child was stopped by this one.
    pub(super) fn take_activity(
        &mut self,
        subagent: &SubagentScope,
        activity: Activity,
        events: &mut Vec<Event>,
    ) -> bool {
        let Some(child) = self.children.get_mut(subagent) else {
            return false;
        };
        child.reports_activity = true;
        child.background = activity.background;
        let was_running = child.is_running;
        match activity.outcome {
            None => {
                self.start(subagent, events);
                false
            }
            Some(outcome) => {
                let is_stopped = outcome == TurnOutcome::Interrupted;
                self.finish(subagent, outcome, events);
                was_running && is_stopped
            }
        }
    }

    /// Reports that a child works, unless it was working already.
    pub(super) fn start(&mut self, subagent: &SubagentScope, events: &mut Vec<Event>) {
        let description = self.describe(subagent);
        let Some(child) = self.children.get_mut(subagent) else {
            return;
        };
        if !std::mem::replace(&mut child.is_running, true) {
            events.push(Event {
                scope: child.parent.clone(),
                anchor: None,
                kind: EventKind::SubagentStarted {
                    subagent: subagent.clone(),
                    call_id: None,
                    description,
                    agent_type: None,
                    prompt: None,
                },
            });
        }
    }

    fn finish(&mut self, subagent: &SubagentScope, outcome: TurnOutcome, events: &mut Vec<Event>) {
        let Some(child) = self.children.get_mut(subagent) else {
            return;
        };
        let mut own = Vec::new();
        child.transcript.close_text(&mut own);
        if let Some(background) = &child.background {
            child.transcript.abandon_calls(background, &mut own);
        }
        events.extend(
            own.into_iter()
                .map(|event| event.with_scope(subagent.clone())),
        );
        if std::mem::take(&mut child.is_running) {
            events.push(Event {
                scope: child.parent.clone(),
                anchor: None,
                kind: EventKind::SubagentFinished {
                    subagent: subagent.clone(),
                    outcome: match outcome {
                        TurnOutcome::Completed => SubagentOutcome::Completed,
                        TurnOutcome::Failed { error } => SubagentOutcome::Failed { error },
                        TurnOutcome::Interrupted => SubagentOutcome::Stopped,
                    },
                    result: None,
                },
            });
        }
    }

    /// Ends every child with the process, and those that others started first.
    pub(super) fn finish_all(&mut self, events: &mut Vec<Event>) {
        let mut subagents: Vec<_> = self.children.keys().cloned().collect();
        subagents.sort_by_key(|subagent| std::cmp::Reverse(self.depth(subagent)));
        for subagent in subagents {
            let error = "The Harness's output ended before the Subagent finished".to_owned();
            if let Some(child) = self.children.get_mut(&subagent) {
                child.background = Some(Background::default());
            }
            self.finish(&subagent, TurnOutcome::Failed { error }, events);
        }
    }

    /// How many Subagents a child is nested in.
    fn depth(&self, subagent: &SubagentScope) -> usize {
        let parent_of = |subagent: &SubagentScope| self.children.get(subagent)?.parent.as_ref();
        let ancestors = std::iter::successors(parent_of(subagent), |parent| parent_of(parent));
        // An agent must not make a cycle, but this has to end if one does.
        ancestors.take(self.children.len()).count()
    }
}
