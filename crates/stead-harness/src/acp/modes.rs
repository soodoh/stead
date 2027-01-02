//! The mode, model and effort of a session, as far as its agent offers a choice.
//!
//! An agent offers them as config options, or in v1 also as `modes` and `models`. A mode stands
//! for an access level or for plan mode if its id is one that agents are known to use for that.
//! Any other mode is left alone, because guessing wrong could allow more than the user did.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::wire::{ConfigOption, ConfigOptionValue};
use crate::capabilities::AccessLevel;
use crate::event::{EventKind, HarnessModel};

/// Something about a session that can be set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Setting {
    Mode,
    Model,
    Effort,
}

impl Setting {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Mode => "mode",
            Self::Model => "model",
            Self::Effort => "effort",
        }
    }

    /// The setting that a config option of an ACP category changes.
    pub(super) fn of_category(category: &str) -> Option<Self> {
        match category {
            "mode" => Some(Self::Mode),
            "model" => Some(Self::Model),
            "thought_level" => Some(Self::Effort),
            _ => None,
        }
    }
}

/// A change to ask the agent for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ConfigChange {
    pub(super) setting: Setting,
    /// The config option to set, or `None` for what v1 has a method of its own for.
    pub(super) option_id: Option<String>,
    pub(super) value: String,
}

/// What a command to change something comes to.
pub(super) enum Action {
    Send(ConfigChange),
    /// There is nothing to ask the agent for now.
    Done,
    /// The agent doesn't offer it.
    Unsupported,
}

/// A setting the agent offers.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Choice {
    /// The config option, or `None` for what v1 has a method of its own for.
    option_id: Option<String>,
    current: String,
}

/// One model offered by an ACP session's `model` config option or legacy v1 `availableModels`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ConfigModel {
    id: String,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

impl From<ConfigOptionValue> for ConfigModel {
    fn from(value: ConfigOptionValue) -> Self {
        Self {
            name: value.name.unwrap_or_else(|| value.value.clone()),
            id: value.value,
            description: value.description,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct SessionConfig {
    mode: Option<Choice>,
    /// Every mode the agent offers, in its order.
    modes: Vec<String>,
    /// The mode the agent was asked for last, until it answers.
    requested_mode: Option<String>,
    /// The latest mode that wasn't plan mode.
    normal_mode: Option<String>,
    /// The access level chosen for when plan mode ends, or `None` for the one before it.
    access_after_plan: Option<AccessLevel>,
    model: Option<Choice>,
    effort: Option<Choice>,
    /// Every effort level the session's active `thought_level` option offers, in the agent's order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    efforts: Vec<String>,
    reported_mode: Option<(Option<AccessLevel>, bool)>,
    reported_model: Option<(String, Option<String>)>,
    /// Every model the session offers, in the agent's order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    models: Vec<ConfigModel>,
    /// Effort levels observed per model id (an ACP `thought_level` option lists only the current
    /// model's efforts).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    model_efforts: BTreeMap<String, Vec<String>>,
    /// Default effort level observed when a brand-new session opened on a model.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    default_efforts: BTreeMap<String, String>,
    /// The profile's default model, captured when a brand-new session opened without a chosen
    /// model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default_model: Option<String>,
    /// The models list and default model most recently emitted in `EventKind::ModelsChanged`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reported_models: Option<(Vec<HarnessModel>, Option<String>)>,
}

/// The access level that a mode stands for.
fn access_of(mode: &str) -> Option<AccessLevel> {
    match normalized(mode).as_str() {
        "default" | "supervised" => Some(AccessLevel::Supervised),
        "acceptedits" | "autoedit" | "autoedits" | "autoacceptedits" => {
            Some(AccessLevel::AutoAcceptEdits)
        }
        "auto" => Some(AccessLevel::Auto),
        "bypasspermissions" | "fullaccess" | "yolo" => Some(AccessLevel::FullAccess),
        // `ask` asks for permission in some agents, and is a mode without any edits in others.
        _ => None,
    }
}

fn is_plan(mode: &str) -> bool {
    matches!(normalized(mode).as_str(), "plan" | "planmode")
}

/// A mode's id without the ways that agents spell the same one differently.
fn normalized(mode: &str) -> String {
    let letters = mode.chars().filter(|c| !matches!(c, '-' | '_' | ' '));
    letters.flat_map(char::to_lowercase).collect()
}

impl SessionConfig {
    /// Takes the config options, which are always all of them.
    pub(super) fn take_options(&mut self, options: Vec<ConfigOption>, is_initial_new: bool) {
        let is_option = |choice: &mut Choice| choice.option_id.is_some();
        // What v1 has methods for isn't among them.
        self.mode.take_if(|choice| is_option(choice));
        self.model.take_if(|choice| is_option(choice));
        self.effort = None;
        self.efforts.clear();
        let mut new_models: Option<Vec<ConfigModel>> = None;
        for option in options {
            let slot = match option.setting {
                Setting::Mode => &mut self.mode,
                Setting::Model => &mut self.model,
                Setting::Effort => &mut self.effort,
            };
            // The first of several for the same setting is the one to prefer.
            if slot
                .as_ref()
                .is_some_and(|choice| choice.option_id.is_some())
            {
                continue;
            }
            *slot = Some(Choice {
                option_id: Some(option.id),
                current: option.current,
            });
            match option.setting {
                Setting::Mode => {
                    self.modes = option.values.into_iter().map(|value| value.value).collect();
                }
                Setting::Model => {
                    new_models = Some(option.values.into_iter().map(ConfigModel::from).collect());
                }
                Setting::Effort => {
                    self.efforts = option.values.into_iter().map(|value| value.value).collect();
                }
            }
        }
        if let Some(models) = new_models
            && !models.is_empty()
        {
            self.models = models;
        }
        if is_initial_new
            && let Some(current_model) = self.model.as_ref().map(|choice| choice.current.clone())
        {
            self.default_model = Some(current_model);
        }
        self.record_current_efforts(is_initial_new);
        self.observe_mode();
    }

    /// Takes the modes that v1 has a method for, unless there is a config option for them.
    pub(super) fn take_modes(&mut self, current: String, modes: Vec<String>) {
        if self.mode.is_none() {
            self.mode = Some(Choice {
                option_id: None,
                current,
            });
            self.modes = modes;
            self.observe_mode();
        }
    }

    /// Takes the model and available models that some v1 agents have a method for, unless there
    /// is a config option.
    pub(super) fn take_models(
        &mut self,
        current: String,
        available: Vec<ConfigOptionValue>,
        is_initial_new: bool,
    ) {
        if self.model.is_none() {
            self.model = Some(Choice {
                option_id: None,
                current: current.clone(),
            });
            if !available.is_empty() {
                self.models = available.into_iter().map(ConfigModel::from).collect();
            }
            if is_initial_new {
                self.default_model = Some(current);
            }
            self.record_current_efforts(is_initial_new);
        }
    }

    /// Attributes the active `thought_level` option's values (and initial default, on a new
    /// session) to whichever model is currently selected. Called from both [`Self::take_options`]
    /// and [`Self::take_models`] so hybrid v1 agents that pair legacy `models` with a
    /// `thought_level` config option keep their effort levels regardless of order.
    fn record_current_efforts(&mut self, is_initial_new: bool) {
        if self.efforts.is_empty() {
            return;
        }
        if let Some(current_model) = self.model.as_ref().map(|choice| choice.current.clone()) {
            self.model_efforts
                .insert(current_model.clone(), self.efforts.clone());
            if is_initial_new
                && let Some(current_effort) =
                    self.effort.as_ref().map(|choice| choice.current.clone())
            {
                self.default_efforts.insert(current_model, current_effort);
            }
        }
    }

    /// Takes a mode that a v1 agent changed to by itself.
    pub(super) fn take_mode(&mut self, mode: String) {
        if let Some(choice) = &mut self.mode {
            choice.current = mode;
            self.observe_mode();
        }
    }

    /// Takes note that the agent has answered a change, and whether it made it.
    pub(super) fn answered(&mut self, change: ConfigChange, is_made: bool) {
        if change.setting == Setting::Mode {
            self.requested_mode
                .take_if(|requested| *requested == change.value);
            if !is_made {
                // What holds is reported again, since it isn't what was asked for.
                self.reported_mode = None;
            }
        }
        // The answer for a config option says itself what is set now.
        if is_made && change.option_id.is_none() {
            match change.setting {
                Setting::Mode => self.take_mode(change.value),
                Setting::Model => {
                    if let Some(choice) = &mut self.model {
                        choice.current = change.value;
                    }
                }
                Setting::Effort => {}
            }
        }
    }

    fn observe_mode(&mut self) {
        if let Some(mode) = self.current_mode().filter(|mode| !is_plan(mode)) {
            self.normal_mode = Some(mode.to_owned());
        }
    }

    /// What is set now, where that isn't what was reported last. `holds_model` leaves out the
    /// model and effort, while an answer is to tell of them.
    pub(super) fn changes(&mut self, report_models: bool, holds_model: bool) -> Vec<EventKind> {
        let mut changes = Vec::new();
        if let Some(mode) = self.current_mode() {
            let plan_mode = is_plan(mode);
            let normal = self.normal_mode.as_deref().and_then(access_of);
            let access_level = if plan_mode {
                self.access_after_plan.or(normal)
            } else {
                normal
            };
            let now = Some((access_level, plan_mode));
            if self.reported_mode != now {
                self.reported_mode = now;
                changes.push(EventKind::ModeChanged {
                    access_level,
                    plan_mode,
                });
            }
        }
        if !holds_model && (self.model.is_some() || self.effort.is_some()) {
            let before = self.reported_model.clone();
            let change = self.model_changed();
            if self.reported_model != before {
                changes.push(change);
            }
        }
        if report_models && !self.models.is_empty() {
            let models: Vec<HarnessModel> = self
                .models
                .iter()
                .map(|model| HarnessModel {
                    id: model.id.clone(),
                    name: model.name.clone(),
                    description: model.description.clone(),
                    effort_levels: self.model_efforts.get(&model.id).cloned(),
                    default_effort: self.default_efforts.get(&model.id).cloned(),
                })
                .collect();
            let now = Some((models.clone(), self.default_model.clone()));
            if self.reported_models != now {
                self.reported_models = now;
                changes.push(EventKind::ModelsChanged {
                    models,
                    default_model: self.default_model.clone(),
                });
            }
        }
        changes
    }

    /// The model and effort in force, which this takes as reported.
    pub(super) fn model_changed(&mut self) -> EventKind {
        let current = |choice: &Option<Choice>| choice.as_ref().map(|it| it.current.clone());
        let model = current(&self.model).unwrap_or_default();
        let effort = current(&self.effort);
        self.reported_model = Some((model.clone(), effort.clone()));
        EventKind::ModelChanged { model, effort }
    }

    /// The model that was reported last.
    pub(super) fn reported_model(&self) -> Option<&str> {
        self.reported_model
            .as_ref()
            .map(|(model, _)| model.as_str())
    }

    /// The access level that was chosen during plan mode, if that has ended in another one. The
    /// agent can end it by itself, in a mode that allows more than the user chose.
    pub(super) fn overdue_access(&mut self) -> Option<ConfigChange> {
        if self.requested_mode.is_some() || self.current_mode().is_none_or(is_plan) {
            return None;
        }
        let level = self.access_after_plan.take()?;
        match self.start_with(level) {
            Action::Send(change) => Some(change),
            Action::Done | Action::Unsupported => None,
        }
    }

    pub(super) fn model(&self) -> Option<&str> {
        self.model.as_ref().map(|choice| choice.current.as_str())
    }

    pub(super) fn has_access(&self, level: AccessLevel) -> bool {
        self.mode_with(level).is_some()
    }

    /// Whether there is a plan mode, and another to go to when it ends.
    pub(super) fn has_plan_mode(&self) -> bool {
        self.plan_mode().is_some() && self.offered_modes().any(|mode| !is_plan(mode))
    }

    pub(super) fn has_model(&self) -> bool {
        self.model.is_some()
    }

    pub(super) fn has_effort(&self) -> bool {
        self.effort.is_some()
    }

    /// Sets the access level a new process starts with, which ends any plan mode that the
    /// session was left in.
    pub(super) fn start_with(&mut self, level: AccessLevel) -> Action {
        match self.mode_with(level).map(str::to_owned) {
            Some(mode) => {
                // An earlier choice must not come back later.
                self.access_after_plan = None;
                self.switch_to(mode)
            }
            None => Action::Unsupported,
        }
    }

    pub(super) fn set_access(&mut self, level: AccessLevel) -> Action {
        if self.coming_mode().is_some_and(is_plan) && self.has_access(level) {
            self.access_after_plan = Some(level);
            return Action::Done;
        }
        self.start_with(level)
    }

    pub(super) fn set_plan_mode(&mut self, enabled: bool) -> Action {
        let Some(plan) = self.plan_mode().filter(|_| self.has_plan_mode()) else {
            return Action::Unsupported;
        };
        if enabled {
            let plan = plan.to_owned();
            // The agent hasn't said yet that it is at the level it was asked for.
            let requested = self.requested_mode.as_deref();
            if let Some(level) = requested.and_then(access_of) {
                self.access_after_plan = Some(level);
            }
            return self.switch_to(plan);
        }
        if !self.coming_mode().is_some_and(is_plan) {
            return Action::Done;
        }
        let chosen = self.access_after_plan;
        let earlier = self.normal_mode.as_deref();
        let mode = chosen
            .and_then(|level| self.mode_with(level))
            .or_else(|| earlier.filter(|earlier| self.offered_modes().any(|it| it == *earlier)))
            .or_else(|| self.mode_with(AccessLevel::Supervised))
            .or_else(|| self.offered_modes().find(|mode| !is_plan(mode)));
        match mode.map(str::to_owned) {
            Some(mode) => self.switch_to(mode),
            None => Action::Unsupported,
        }
    }

    /// The change that gives a setting a new value.
    pub(super) fn set(&self, setting: Setting, value: String) -> Action {
        let choice = match setting {
            Setting::Mode => &self.mode,
            Setting::Model => &self.model,
            Setting::Effort => &self.effort,
        };
        choice.as_ref().map_or(Action::Unsupported, |choice| {
            Action::Send(ConfigChange {
                setting,
                option_id: choice.option_id.clone(),
                value,
            })
        })
    }

    fn switch_to(&mut self, mode: String) -> Action {
        if self.coming_mode() == Some(mode.as_str()) {
            return Action::Done;
        }
        self.requested_mode = Some(mode.clone());
        self.set(Setting::Mode, mode)
    }

    fn current_mode(&self) -> Option<&str> {
        self.mode.as_ref().map(|choice| choice.current.as_str())
    }

    /// The mode once the agent has done what it was asked for.
    fn coming_mode(&self) -> Option<&str> {
        self.requested_mode
            .as_deref()
            .or_else(|| self.current_mode())
    }

    fn offered_modes(&self) -> impl Iterator<Item = &str> {
        let modes = self.modes.iter().map(String::as_str);
        modes.filter(|_| self.mode.is_some())
    }

    fn mode_with(&self, level: AccessLevel) -> Option<&str> {
        self.offered_modes()
            .find(|mode| access_of(mode) == Some(level))
    }

    fn plan_mode(&self) -> Option<&str> {
        self.offered_modes().find(|mode| is_plan(mode))
    }
}
