//! What the mapper remembers about the model options of a Harness's process: what Steady asked it
//! to change, and what it last said.
//!
//! The mapper only works out what a report answers. What that means for the Thread is for
//! [`model_options::settle`](crate::model_options::settle), which knows what the Thread chose.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use stead_harness::{ModelOptionValue, ReportedModelOption};

use super::is_false;

/// What is known of the model options of one process. It is cleared when the process ends.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OptionsState {
    /// The changes that Steady asked for and the Harness hasn't answered, in order. That can be
    /// for an option that the model lacks, which the Harness answers too.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pending: Vec<AskedOption>,
    /// The options whose change the Harness refused, until a report that counts says how they are
    /// set.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    refused_changes: BTreeSet<String>,
    /// What the process was launched with. Its first report answers that.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    launched_with: BTreeMap<String, ModelOptionValue>,
    /// Whether a report is due, for a new process or after a change of model. Until it is there,
    /// nobody knows at what speed a Turn would run.
    #[serde(skip_serializing_if = "is_false")]
    awaits_report: bool,
    /// Whether the Harness has answered a change of model, so that its next report is the one that
    /// goes with it, and answers no change of an option.
    #[serde(skip_serializing_if = "is_false")]
    is_model_report_next: bool,
    /// Whether the Harness has named another model already, before it answered the change to it.
    #[serde(skip_serializing_if = "is_false")]
    is_next_model_named: bool,
    /// Whether the process has reported its options, for any model.
    #[serde(skip_serializing_if = "is_false")]
    has_report: bool,
    /// The last report, unless the model has changed since. While a change of model has no answer, it
    /// can be about the next one already.
    #[serde(skip_serializing_if = "Option::is_none")]
    reported: Option<Vec<ReportedModelOption>>,
    /// The last reason why each option is held back that got a notice.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub noticed: BTreeMap<String, String>,
    /// The speeds that the Thread didn't choose and the Harness didn't set back.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub refused: BTreeMap<String, ModelOptionValue>,
    /// The speeds that were set back while a change of model had no answer yet, which the user is
    /// still to be told.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    set_back_before: Vec<AskedOption>,
    /// Whether the process is to be replaced to set a speed back.
    #[serde(skip_serializing_if = "is_false")]
    pub is_replaced_for_speed: bool,
}

/// What kind of `ModelChanged` event the Harness just sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModelChangeKind {
    /// Answers a queued `SetModel` command (a `ModelOptionsChanged` follows right after it).
    SetModel,
    /// Answers a queued `SetEffort` command (no unchanged `ModelOptionsChanged` follows it).
    /// `awaits_model` says whether a `SetModel` is still queued in Steady after this answer.
    SetEffort { awaits_model: bool },
    /// Unsolicited change by the Harness (no `SetModel` or `SetEffort` was pending).
    Unsolicited,
}

/// An option that Steady asked the Harness to set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskedOption {
    /// The option's id.
    pub option: String,
    /// The value asked for.
    pub value: ModelOptionValue,
    /// The speed that this sets back, if the Thread didn't choose the one it had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instead_of: Option<ModelOptionValue>,
}

/// A Harness's report of its model options, and what it is an answer to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelOptionsUpdate {
    /// All the options that the model offers.
    pub options: Vec<ReportedModelOption>,
    /// Whether it is the first of a process or a model, or answers a change that Steady asked for.
    /// Any other says what the Harness changed by itself.
    pub is_answer: bool,
    /// The changes that it answers, whether they were carried out or not.
    pub answered: Vec<AskedOption>,
    /// The speeds that were set back since the last update, for the model before this one.
    pub set_back_before: Vec<AskedOption>,
    /// The options on offer with a change that is still to be answered.
    pub unsettled: BTreeSet<String>,
    /// The options that have another value than in the report before.
    pub changed: BTreeSet<String>,
    /// The options whose change the Harness refused, which the Thread then goes on without.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub refused: BTreeSet<String>,
}

/// The entry for the option `id`.
fn find<'a>(options: &'a [ReportedModelOption], id: &str) -> Option<&'a ReportedModelOption> {
    options.iter().find(|reported| reported.option.id == id)
}

/// The value of the option `id`.
fn value<'a>(options: &'a [ReportedModelOption], id: &str) -> Option<&'a ModelOptionValue> {
    find(options, id).map(|reported| &reported.value)
}

impl OptionsState {
    /// Records what a new process is launched with. `awaits_report` says whether the Harness is
    /// sure to report its options before the first Turn.
    pub fn launched(&mut self, options: BTreeMap<String, ModelOptionValue>, awaits_report: bool) {
        self.launched_with = options;
        self.awaits_report = awaits_report;
    }

    /// Records a change that Steady has a command for.
    pub fn ask(&mut self, asked: AskedOption) {
        // What the Harness said to an earlier change doesn't count for this one.
        self.refused_changes.remove(&asked.option);
        self.pending.push(asked);
    }

    /// Records that the Harness has refused to change the option `id`.
    pub(super) fn change_refused(&mut self, id: &str) {
        self.refused_changes.insert(id.to_owned());
    }

    /// Records that Steady asked for a model. A Harness that has reported options reports those of
    /// that model too, also when it had it already.
    pub fn model_asked(&mut self) {
        self.awaits_report |= self.has_report;
    }

    /// Records that the Harness has said which model is in force, whether that `is_other` than
    /// the last one, and what `kind` of `ModelChanged` it is.
    ///
    /// The options of another model can't be compared with the last one's. But the answer to an
    /// earlier change can name the next model already, and what the Harness reports then can still
    /// answer a change of an option. So what is known is kept until a change of model is answered.
    pub(super) fn model_named(&mut self, is_other: bool, kind: ModelChangeKind) {
        self.is_next_model_named |= is_other;
        match kind {
            ModelChangeKind::SetModel => {
                self.is_model_report_next = true;
                self.awaits_report = true;
                if std::mem::take(&mut self.is_next_model_named) {
                    self.reported = None;
                    self.refused.clear();
                }
            }
            ModelChangeKind::SetEffort { awaits_model } => {
                // No unchanged options report follows a change of effort. When no change of model
                // is pending, clear `refused` for the new model while keeping `reported` so a
                // later option answer isn't dropped if the options stayed the same.
                if !awaits_model && std::mem::take(&mut self.is_next_model_named) {
                    self.refused.clear();
                }
            }
            ModelChangeKind::Unsolicited => {
                // When the Harness switches to another model by itself, the contract requires a
                // `ModelOptionsChanged` right after this `ModelChanged`, even if the options stay
                // the same.
                if std::mem::take(&mut self.is_next_model_named) {
                    self.reported = None;
                    self.refused.clear();
                    self.awaits_report = true;
                }
            }
        }
    }

    /// Whether the process has reported its options, for any model. Only such a Harness is sure to
    /// answer each change of the model and effort.
    pub fn has_report(&self) -> bool {
        self.has_report
    }

    /// The changes of model options that Steady asked for and the Harness hasn't answered yet, in
    /// order.
    pub fn pending(&self) -> &[AskedOption] {
        &self.pending
    }

    /// The changes that the Harness hasn't made yet, each with what it last said of the option. The
    /// ones of options that the model lacks aren't among them, since there is nothing left to set.
    fn not_made(&self) -> impl Iterator<Item = (&AskedOption, Option<&ReportedModelOption>)> {
        let pending = self.pending.iter();
        pending.filter_map(|asked| match &self.reported {
            None => Some((asked, None)),
            Some(reported) => {
                let now = find(reported, &asked.option)?;
                (now.value != asked.value).then_some((asked, Some(now)))
            }
        })
    }

    /// Whether a message that starts a Turn has to wait, because it could run at a speed that the
    /// Thread didn't choose: a report is due, or a speed other than standard is still to change, also
    /// when the user asked for that.
    pub fn holds_prompts(&self) -> bool {
        let is_fast =
            |now: &ReportedModelOption| now.option.is_speed() && now.value != now.option.standard();
        self.awaits_report
            || self.holds_steers()
            || self.not_made().any(|(_, now)| now.is_some_and(is_fast))
    }

    /// Whether a message for the running Turn has to wait: Steady sets back a speed that the Thread
    /// didn't choose, and the Harness hasn't answered.
    pub fn holds_steers(&self) -> bool {
        self.not_made().any(|(asked, _)| asked.instead_of.is_some())
    }

    /// Takes in a report. It `is_current` unless a change of model has no answer yet. Then it can be
    /// about either model, so nothing comes of it but that it can answer a change of an option.
    pub(super) fn take_report(
        &mut self,
        options: &[ReportedModelOption],
        is_current: bool,
    ) -> Option<ModelOptionsUpdate> {
        self.has_report = true;
        let is_of_model = std::mem::take(&mut self.is_model_report_next);
        let before = self.reported.replace(options.to_vec());
        let count = match &before {
            Some(before) if !is_of_model => self.answers(before, options, is_current),
            _ => 0,
        };
        let mut answered: Vec<AskedOption> = self.pending.drain(..count).collect();
        if !is_current {
            // A change of model is still unanswered, and this process reports options, so that
            // model's report is due even if the change was queued before the first report.
            self.awaits_report = true;
            // One that wasn't set back is looked at again with the next model.
            self.set_back_before
                .extend(answered.into_iter().filter(|it| {
                    it.instead_of.is_some() && value(options, &it.option) == Some(&it.value)
                }));
            return None;
        }
        let launched = std::mem::take(&mut self.launched_with).into_iter();
        answered.extend(launched.map(|(option, value)| AskedOption {
            option,
            value,
            instead_of: None,
        }));
        let is_due = std::mem::take(&mut self.awaits_report);
        let is_other = |id: &str, new: &ModelOptionValue| {
            let old = before.as_deref().and_then(|before| value(before, id));
            old.is_some_and(|old| old != new)
        };
        let changed = options
            .iter()
            .filter(|it| is_other(&it.option.id, &it.value))
            .map(|it| it.option.id.clone())
            .collect();
        let unsettled = self.pending.iter().map(|asked| &asked.option);
        let unsettled = unsettled.filter(|id| find(options, id).is_some());
        Some(ModelOptionsUpdate {
            options: options.to_vec(),
            is_answer: is_due || before.is_none() || !answered.is_empty(),
            answered,
            set_back_before: std::mem::take(&mut self.set_back_before),
            unsettled: unsettled.cloned().collect(),
            changed,
            refused: std::mem::take(&mut self.refused_changes),
        })
    }

    /// How many of the pending changes the report `now` answers, after the one `before`.
    ///
    /// A Harness reports its options once after every change of an option, in order. So a report
    /// answers at most the first pending change: when that option changed at all (carried out,
    /// held back, or already superseded), when nothing changed (a refusal or a no-op carry-out),
    /// or when a model change is still unanswered so the report may already be about another
    /// model. Otherwise, a report that changes only other options while the first stays as it was
    /// is about what the Harness did by itself.
    fn answers(
        &self,
        before: &[ReportedModelOption],
        now: &[ReportedModelOption],
        is_current: bool,
    ) -> usize {
        let Some(first) = self.pending.first() else {
            return 0;
        };
        let is_first_as_it_was = find(before, &first.option) == find(now, &first.option);
        usize::from(!is_first_as_it_was || before == now || !is_current)
    }
}
