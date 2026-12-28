//! Model options: switches and choices that a Harness offers for some of its models, such as
//! fast mode.
//!
//! An adapter [declares](crate::adapter::Adapter::model_options) which ones its Harness can have,
//! for use before a session has said. A running one reports those that its current model offers,
//! with a [`ModelOptionsChanged`](crate::event::EventKind::ModelOptionsChanged).

use serde::{Deserialize, Serialize};

/// The [category](ModelOption::category) of the options that change how fast the model runs, and
/// may change what it costs. Clients and Steady find them by it, never by an id.
pub const SPEED_CATEGORY: &str = "speed";

/// An option that a Harness has for some of its models.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOption {
    /// The Harness's own id for it, such as `fast`. It is never `effort`, which isn't a model
    /// option.
    pub id: String,
    /// Its name, to show.
    pub name: String,
    /// What it does, and what it costs if that differs. It can be empty.
    pub description: String,
    /// What sort of option it is, such as [`SPEED_CATEGORY`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// The values that a choice can have, in the Harness's order. A switch has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<ModelOptionChoice>,
}

/// One value of a [`ModelOption`] that is a choice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOptionChoice {
    /// The Harness's own id for it.
    pub value: String,
    /// Its name, to show.
    pub name: String,
}

/// The value of a [`ModelOption`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ModelOptionValue {
    /// Whether a switch is on.
    Switch(bool),
    /// One of a choice's [values](ModelOptionChoice::value).
    Choice(String),
}

impl ModelOption {
    /// Whether it is a switch, rather than a choice.
    pub fn is_switch(&self) -> bool {
        self.choices.is_empty()
    }

    /// Whether it changes how fast the model runs.
    pub fn is_speed(&self) -> bool {
        self.category.as_deref() == Some(SPEED_CATEGORY)
    }

    /// What a speed is when nobody chose one: off, or the first choice.
    pub fn standard(&self) -> ModelOptionValue {
        match self.choices.first() {
            None => ModelOptionValue::Switch(false),
            Some(first) => ModelOptionValue::Choice(first.value.clone()),
        }
    }

    /// `value` as this option takes it, or `None` when it doesn't.
    ///
    /// The text `true` or `false` sets a switch, because the value may have been chosen before
    /// anyone knew that the option is one. Nothing sets a choice but one of its values.
    pub fn accept(&self, value: &ModelOptionValue) -> Option<ModelOptionValue> {
        if !self.is_switch() {
            let is_listed = |text: &String| self.choices.iter().any(|it| it.value == *text);
            return match value {
                ModelOptionValue::Choice(text) if is_listed(text) => Some(value.clone()),
                _ => None,
            };
        }
        match value {
            ModelOptionValue::Switch(_) => Some(value.clone()),
            ModelOptionValue::Choice(text) => text.parse().ok().map(ModelOptionValue::Switch),
        }
    }
}

/// A [`ModelOption`] that a Harness's current model offers, and how it is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportedModelOption {
    /// The option.
    #[serde(flatten)]
    pub option: ModelOption,
    /// The value in force, whatever was asked for.
    pub value: ModelOptionValue,
    /// Why the Harness holds back what was asked for, such as during a cooldown, while it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_back: Option<String>,
}

/// What an adapter can say about the model options of its Harness without a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeclaredModelOptions {
    /// These are all that the Harness can have, over all its models.
    Known(Vec<ModelOption>),
    /// Only a session can say, as for a Harness that Stead knows no more of than its ACP.
    Unknown,
}

impl Default for DeclaredModelOptions {
    /// The Harness has none.
    fn default() -> Self {
        Self::Known(Vec::new())
    }
}
