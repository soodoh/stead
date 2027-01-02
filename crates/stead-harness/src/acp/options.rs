//! The model options of a session: what the current model offers, the changes that wait for their
//! turn, and what Steady has been told.
//!
//! Steady matches what an adapter says to its commands by the order alone, as
//! [`EventKind::ModelOptionsChanged`](crate::event::EventKind::ModelOptionsChanged) sets out. From
//! the first report on, the adapter owes it one `ModelChanged` for each `SetModel` and
//! `SetEffort`, and one report for each `SetModelOption`. Until that first report, which an agent
//! without model options never gets, none of that holds.
//!
//! An agent can change one option because another was set, so the changes are sent one at a time,
//! after those of the model and effort.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::modes::Setting;
use crate::command::CommandId;
use crate::model_option::{ModelOptionValue, ReportedModelOption};

/// A change of a model option that a command asks for.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct OptionChange {
    pub(super) command_id: CommandId,
    pub(super) option: String,
    pub(super) value: ModelOptionValue,
}

/// A `SetModel` or `SetEffort` that has no `ModelChanged` yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ModelCommand {
    setting: Setting,
    is_answered: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct ModelOptions {
    /// What the current model offers, as the agent last listed it.
    offered: Vec<ReportedModelOption>,
    /// Whether there are to be reports, as there are once the agent offered an option or a command
    /// asked to set one.
    reports: bool,
    /// The last report, once there is one.
    reported: Option<Vec<ReportedModelOption>>,
    /// The changes that wait to be sent.
    queued: VecDeque<OptionChange>,
    /// The option, and the value, of the change that the agent has and hasn't answered.
    sent: Option<(String, ModelOptionValue)>,
    /// The value that each option was last asked to take, which someone chose.
    asked: BTreeMap<String, ModelOptionValue>,
    /// The faster speeds that the agent stayed at when it was asked for standard. Steady doesn't
    /// ask again while they last, so no message waits for that.
    kept: BTreeMap<String, ModelOptionValue>,
    /// In the order of the commands.
    model_commands: VecDeque<ModelCommand>,
    /// The ids of the hidden options that were logged.
    logged: BTreeSet<String>,
}

fn find<'a>(options: &'a [ReportedModelOption], id: &str) -> Option<&'a ReportedModelOption> {
    options.iter().find(|reported| reported.option.id == id)
}

impl ModelOptions {
    /// Takes all that the current model offers now.
    pub(super) fn take(&mut self, offered: Vec<ReportedModelOption>) {
        self.reports |= !offered.is_empty();
        self.offered = offered;
    }

    /// The ones of `hidden` that weren't logged before.
    pub(super) fn newly_hidden(&mut self, hidden: Vec<Value>) -> Vec<Value> {
        let is_new = |option: &Value| {
            let id = option["configId"]
                .as_str()
                .or_else(|| option["id"].as_str());
            let key = id.map_or_else(|| option.to_string(), str::to_owned);
            self.logged.insert(key)
        };
        hidden.into_iter().filter(is_new).collect()
    }

    pub(super) fn is_offered(&self) -> bool {
        !self.offered.is_empty()
    }

    /// Whether there are to be reports, from which on each command is owed an answer.
    pub(super) fn is_reporting(&self) -> bool {
        self.reports
    }

    /// Records that a command is owed a report, even if the model offers no option.
    pub(super) fn expect_report(&mut self) {
        self.reports = true;
    }

    pub(super) fn has_reported(&self) -> bool {
        self.reported.is_some()
    }

    /// Records a `SetModel` or `SetEffort`.
    pub(super) fn model_asked(&mut self, setting: Setting) {
        let command = ModelCommand {
            setting,
            is_answered: false,
        };
        self.model_commands.push_back(command);
    }

    /// Records that the oldest unanswered change of `setting` has its answer.
    pub(super) fn model_answered(&mut self, setting: Setting) {
        let mut commands = self.model_commands.iter_mut();
        let command = commands.find(|it| it.setting == setting && !it.is_answered);
        if let Some(command) = command {
            command.is_answered = true;
        }
    }

    /// Takes the changes of the model and effort that can be told of now, which keeps the order of
    /// the commands.
    pub(super) fn take_answered(&mut self) -> Vec<Setting> {
        let mut answered = Vec::new();
        while self.model_commands.front().is_some_and(|it| it.is_answered) {
            let command = self.model_commands.pop_front();
            answered.extend(command.map(|it| it.setting));
        }
        answered
    }

    /// Whether the agent hasn't answered for the model or effort yet.
    pub(super) fn awaits_model_or_effort(&self) -> bool {
        !self.model_commands.is_empty()
    }

    /// Whether a `SetModel` is unanswered.
    fn awaits_set_model(&self) -> bool {
        let mut commands = self.model_commands.iter();
        commands.any(|it| it.setting == Setting::Model)
    }

    /// Whether a change of an option is still to be answered.
    pub(super) fn awaits_option(&self) -> bool {
        self.sent.is_some() || !self.queued.is_empty()
    }

    pub(super) fn queue(&mut self, change: OptionChange) {
        self.queued.push_back(change);
    }

    /// The commands that aren't written yet.
    pub(super) fn queued(&self) -> impl Iterator<Item = &CommandId> {
        self.queued.iter().map(|change| &change.command_id)
    }

    /// Takes the change whose turn it is, once nothing that it has to come after is unanswered.
    /// The value is the one to send, or `None` when the model doesn't offer it.
    pub(super) fn next_change(&mut self) -> Option<(OptionChange, Option<ModelOptionValue>)> {
        if self.sent.is_some() || self.awaits_model_or_effort() {
            return None;
        }
        let change = self.queued.pop_front()?;
        let offered = find(&self.offered, &change.option);
        let value = offered.and_then(|it| it.option.accept(&change.value));
        let asked = value.clone().unwrap_or_else(|| change.value.clone());
        self.asked.insert(change.option.clone(), asked);
        self.sent = value.clone().map(|value| (change.option.clone(), value));
        Some((change, value))
    }

    /// Records that the agent has answered the change it has, once what the answer lists is
    /// [taken](Self::take).
    pub(super) fn answered(&mut self, is_refused: bool) {
        let Some((id, value)) = self.sent.take() else {
            return;
        };
        let Some(now) = find(&self.offered, &id).filter(|it| it.option.is_speed()) else {
            return;
        };
        let standard = now.option.standard();
        // The Thread goes back from a faster speed that was refused, so nobody has chosen it.
        if is_refused && value != standard {
            self.asked.remove(&id);
        }
        if value == standard && now.value != standard {
            self.kept.insert(id, now.value.clone());
        }
    }

    /// Whether the model offers a speed at other than standard that nobody here asked for, and
    /// that Steady is still to set back.
    fn has_unasked_speed(&self) -> bool {
        let mut speeds = self.offered.iter().filter(|it| it.option.is_speed());
        speeds.any(|speed| {
            let id = &speed.option.id;
            speed.value != speed.option.standard()
                && self.asked.get(id) != Some(&speed.value)
                && self.kept.get(id) != Some(&speed.value)
        })
    }

    /// Whether a message has to wait, because the options that it would run with aren't settled.
    ///
    /// A generic agent's new model can bring a speed that the agent remembered, even if it never
    /// offered an option before, so such a message waits for the answer for every change of model.
    pub(super) fn holds_messages(&self, is_generic: bool) -> bool {
        self.awaits_option()
            || ((is_generic || self.is_reporting()) && self.awaits_set_model())
            || self.has_unasked_speed()
    }

    /// Whether what is offered isn't what was reported last.
    pub(super) fn has_unreported_change(&self) -> bool {
        self.reported.as_ref() != Some(&self.offered)
    }

    /// Records that another model is in force, whose speed Steady asks about again.
    pub(super) fn model_switched(&mut self) {
        self.kept.clear();
    }

    /// A report of what is offered now, which is due whether or not it differs from the last.
    pub(super) fn report(&mut self) -> Vec<ReportedModelOption> {
        // Steady takes an option that a report lacks from the Thread, unless it is about a model
        // that is still to change.
        if !self.awaits_set_model() {
            let offered = &self.offered;
            self.asked.retain(|id, _| find(offered, id).is_some());
        }
        // A speed that has another value now, or that was chosen since, is no longer one that
        // Steady gave up on.
        let (offered, asked) = (&self.offered, &self.asked);
        self.kept.retain(|id, kept| {
            find(offered, id).is_none_or(|it| it.value == *kept && asked.get(id) != Some(kept))
        });
        self.reported = Some(self.offered.clone());
        self.offered.clone()
    }

    /// The report of what the agent changed by itself, if that is due. While a command is
    /// unanswered, its answer carries the change.
    pub(super) fn unsolicited_report(&mut self) -> Option<Vec<ReportedModelOption>> {
        let last = self
            .reported
            .as_ref()
            .filter(|last| **last != self.offered)?;
        if self.awaits_model_or_effort() || self.awaits_option() {
            return None;
        }
        // The Thread takes over a speed that the agent turned off, which nobody chose then.
        for speed in self.offered.iter().filter(|it| it.option.is_speed()) {
            let id = &speed.option.id;
            let is_new = find(last, id).is_some_and(|it| it.value != speed.value);
            if is_new && speed.value == speed.option.standard() {
                self.asked.remove(id);
            }
        }
        Some(self.report())
    }

    /// The report that answers a change of the option `id`. One that changes other options only
    /// would pass for the agent's own, so the last one is repeated then, and what else changed
    /// follows by itself.
    pub(super) fn answer_report(&mut self, id: &str) -> Vec<ReportedModelOption> {
        match &self.reported {
            Some(last) if find(last, id) == find(&self.offered, id) => last.clone(),
            _ => self.report(),
        }
    }

    /// The speed in force as `turn_usage` names it, or `None` without a speed option.
    pub(super) fn speed(&self) -> Option<String> {
        let mut speeds = self
            .offered
            .iter()
            .filter(|it| it.option.is_speed())
            .peekable();
        speeds.peek()?;
        let faster = speeds.find(|it| it.value != it.option.standard());
        let name = match faster.map(|it| &it.value) {
            Some(ModelOptionValue::Choice(value)) => value.clone(),
            Some(ModelOptionValue::Switch(_)) => "on".to_owned(),
            None => "standard".to_owned(),
        };
        Some(name)
    }
}
