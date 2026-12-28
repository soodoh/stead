//! What Steady knows about the model options of a Harness: the ones it can offer, the values they
//! take, and which of them change the speed.
//!
//! A session's last [`Report`] counts while the Thread still runs on the profile and model that it
//! is for. Until then, and after that, there is only what the adapter
//! [declares](stead_harness::Adapter::model_options), which may be nothing: a value is then kept
//! as it is, and [takes its form](ModelOptions::accept) once a session has said what the option is.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use stead_harness::{
    Capability, DeclaredModelOptions, Harness, ModelOption, ModelOptionValue as HarnessValue,
    ReportedModelOption,
};
use stead_protocol::thread::{
    self as wire, MAX_MODEL_OPTIONS, MAX_OPTION_LEN, ModelOptionValue, Thread,
};

use crate::harnesses::adapter;
use crate::settings::sections::{DefaultModel, OptionValue};

/// The key in `threads.default_model.options` that is the effort. It is never a model option.
pub const EFFORT: &str = "effort";

/// The values that a Thread chose, by the options' ids.
pub type Chosen = BTreeMap<String, ModelOptionValue>;

/// The adapters' form of a value.
pub fn to_harness(value: &ModelOptionValue) -> HarnessValue {
    match value {
        ModelOptionValue::Switch(on) => HarnessValue::Switch(*on),
        ModelOptionValue::Choice(text) => HarnessValue::Choice(text.clone()),
    }
}

/// The wire's form of a value.
fn to_wire(value: HarnessValue) -> ModelOptionValue {
    match value {
        HarnessValue::Switch(on) => ModelOptionValue::Switch(on),
        HarnessValue::Choice(text) => ModelOptionValue::Choice(text),
    }
}

/// The options that a Harness last said it offers, and what they are for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// The slug of the Harness profile that it ran under.
    pub profile: String,
    /// The id of that profile's Harness, which the settings can change.
    pub harness: String,
    /// The model that the Thread had chosen for it.
    pub model: Option<String>,
    /// The options.
    pub options: Vec<ReportedModelOption>,
}

impl Report {
    /// Whether it is about what `thread` runs on, whose profile is for `harness`.
    pub fn is_of(&self, thread: &Thread, harness: &Harness) -> bool {
        self.profile == thread.profile && self.harness == harness.id && self.model == thread.model
    }
}

/// The model options of one Harness, as far as Steady knows them.
pub struct ModelOptions<'a> {
    harness: &'static Harness,
    declared: DeclaredModelOptions,
    /// The last report of a session of this Harness, whatever profile and model it is for.
    report: Option<&'a Report>,
}

impl<'a> ModelOptions<'a> {
    /// Those of `harness`, of which a session last said `report`.
    pub fn of(harness: &'static Harness, report: Option<&'a Report>) -> Self {
        Self {
            harness,
            declared: adapter::declared_model_options(harness),
            report: report.filter(|report| report.harness == harness.id),
        }
    }

    /// The report, if it is about what `thread` runs on.
    fn report_for(&self, thread: &Thread) -> Option<&'a Report> {
        self.report
            .filter(|report| report.is_of(thread, self.harness))
    }

    /// What `thread`, which runs this Harness, is offered.
    pub fn offered(&self, thread: &Thread) -> Vec<wire::ModelOption> {
        if let Some(report) = self.report_for(thread) {
            let options = report.options.iter().cloned();
            return options
                .map(|reported| wire::ModelOption {
                    value: Some(to_wire(reported.value)),
                    held_back: reported.held_back,
                    ..offered(reported.option)
                })
                .collect();
        }
        let declared = declared_options(&self.declared)
            .unwrap_or_default()
            .into_iter();
        declared.cloned().map(offered).collect()
    }

    /// `value` in the form that the option `id` takes it in. The error says why the option can't have
    /// it, and what is valid.
    ///
    /// The last report counts for a Thread that is `unchanged` in what it runs on. For any other,
    /// it is what the adapter declares.
    pub fn check(
        &self,
        unchanged: Option<&Thread>,
        id: &str,
        value: &ModelOptionValue,
    ) -> Result<ModelOptionValue, String> {
        let reported = unchanged.and_then(|thread| self.report_for(thread));
        let known = match (reported, &self.declared) {
            (Some(report), _) => Some(report.options.iter().map(|it| &it.option).collect()),
            (None, declared) => declared_options(declared),
        };
        check(self.harness, known.as_deref(), id, value)
    }

    /// What is known of the option `id`, for any model.
    fn find(&self, id: &str) -> Option<&ModelOption> {
        let reported = self.report.into_iter().flat_map(|report| &report.options);
        let declared = declared_options(&self.declared).unwrap_or_default();
        let mut options = reported.map(|it| &it.option).chain(declared);
        options.find(|option| option.id == id)
    }

    /// Whether the option `id` changes the speed, and with it what a Turn costs.
    pub fn is_speed(&self, id: &str) -> bool {
        self.find(id).is_some_and(ModelOption::is_speed)
    }

    /// Whether the option `id` may change the speed: it does, or nobody knows yet what it is.
    pub fn may_be_speed(&self, id: &str) -> bool {
        match self.find(id) {
            Some(option) => option.is_speed(),
            None => self.declared == DeclaredModelOptions::Unknown,
        }
    }

    /// What the option `id` is set to when the user clears it, if that is known: a speed goes back
    /// to standard. Any other is for the Harness to choose.
    pub fn cleared(&self, id: &str) -> Option<HarnessValue> {
        let option = self.find(id)?;
        option.is_speed().then(|| option.standard())
    }
}

/// The options that an adapter declares, or `None` when it can't say.
fn declared_options(declared: &DeclaredModelOptions) -> Option<Vec<&ModelOption>> {
    match declared {
        DeclaredModelOptions::Known(options) => Some(options.iter().collect()),
        DeclaredModelOptions::Unknown => None,
    }
}

/// An option without the value in force.
fn offered(option: ModelOption) -> wire::ModelOption {
    let choices = option.choices.into_iter();
    wire::ModelOption {
        id: option.id,
        name: option.name,
        description: option.description,
        category: option.category,
        choices: choices
            .map(|choice| wire::ModelOptionChoice {
                value: choice.value,
                name: choice.name,
            })
            .collect(),
        value: None,
        held_back: None,
    }
}

/// Gives the values in `chosen` the form that these options take them in. One that an option can't
/// have stays as it is.
pub fn accept(chosen: &mut Chosen, options: &[ReportedModelOption]) {
    for ReportedModelOption { option, .. } in options {
        if let Some(value) = chosen.get_mut(&option.id)
            && let Some(accepted) = option.accept(&to_harness(value))
        {
            *value = to_wire(accepted);
        }
    }
}

/// Why no model option can be called `id`, or have `value`, whatever the Harness, if so.
pub fn check_form(id: &str, value: Option<&ModelOptionValue>) -> Result<(), String> {
    if id == EFFORT {
        return Err("`effort` isn't a model option, but a setting of its own".to_owned());
    }
    let text = match value {
        Some(ModelOptionValue::Choice(text)) => Some(text.as_str()),
        _ => None,
    };
    check_text(id, "the id of a model option")?;
    text.map_or(Ok(()), |text| {
        check_text(text, "the value of a model option")
    })
}

fn check_text(text: &str, what: &str) -> Result<(), String> {
    if text.trim().is_empty() || text.len() > MAX_OPTION_LEN {
        return Err(format!(
            "{what} can't be blank or longer than {MAX_OPTION_LEN} bytes"
        ));
    }
    Ok(())
}

fn check(
    harness: &Harness,
    known: Option<&[&ModelOption]>,
    id: &str,
    value: &ModelOptionValue,
) -> Result<ModelOptionValue, String> {
    check_form(id, Some(value))?;
    let Some(known) = known else {
        return Ok(value.clone());
    };
    let Some(option) = known.iter().find(|option| option.id == id) else {
        let name = harness.name;
        if known.is_empty() {
            return Err(format!("{name} offers no model options, so not `{id}`"));
        }
        let valid = known.iter();
        let valid = valid.map(|option| format!("`{}` ({})", option.id, values(option)));
        let valid = valid.collect::<Vec<_>>().join(", ");
        return Err(format!(
            "{name} doesn't offer the model option `{id}`; the valid ones are {valid}"
        ));
    };
    let accepted = option.accept(&to_harness(value));
    accepted.map(to_wire).ok_or_else(|| {
        let value = match value {
            ModelOptionValue::Switch(on) => on.to_string(),
            ModelOptionValue::Choice(text) => format!("{text:?}"),
        };
        let valid = values(option);
        format!("the model option `{id}` can't be {value}; the valid values are {valid}")
    })
}

/// The values that an option can have, to show.
fn values(option: &ModelOption) -> String {
    if option.is_switch() {
        return "true or false".to_owned();
    }
    let choices = option.choices.iter();
    let choices = choices.map(|choice| format!("{:?}", choice.value));
    choices.collect::<Vec<_>>().join(", ")
}

/// Why a Thread can't have more model options than [`MAX_MODEL_OPTIONS`].
pub fn too_many() -> String {
    format!("a Thread can't have more than {MAX_MODEL_OPTIONS} model options")
}

/// An option in `threads.default_model.options` that the profile's Harness can't have.
#[derive(Debug, PartialEq, Eq)]
pub struct LeftOut {
    /// Its key there.
    pub key: String,
    /// Why not.
    pub reason: String,
}

/// What `threads.default_model.options` comes to for a Harness.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Defaults {
    /// The effort.
    pub effort: Option<String>,
    /// The model options.
    pub model_options: Chosen,
    /// The options that the Harness can't have.
    pub left_out: Vec<LeftOut>,
}

impl Defaults {
    /// What the options in `default` whose keys are `wanted` come to for `harness`.
    pub fn of(
        default: &DefaultModel,
        harness: &'static Harness,
        wanted: impl Fn(&str) -> bool,
    ) -> Self {
        let declared = adapter::declared_model_options(harness);
        let known = declared_options(&declared);
        let mut defaults = Self::default();
        for (key, value) in &default.options {
            if !wanted(key) {
                continue;
            }
            let problem = if key == EFFORT {
                effort(harness, value).map(|effort| defaults.effort = Some(effort))
            } else if defaults.model_options.len() == MAX_MODEL_OPTIONS {
                Err(too_many())
            } else {
                let value = match value {
                    OptionValue::Switch(on) => ModelOptionValue::Switch(*on),
                    OptionValue::Choice(text) => ModelOptionValue::Choice(text.clone()),
                };
                check(harness, known.as_deref(), key, &value).map(|value| {
                    defaults.model_options.insert(key.clone(), value);
                })
            };
            if let Err(reason) = problem {
                let key = key.clone();
                defaults.left_out.push(LeftOut { key, reason });
            }
        }
        defaults
    }
}

/// The effort that `value` is for `harness`.
fn effort(harness: &Harness, value: &OptionValue) -> Result<String, String> {
    let OptionValue::Choice(effort) = value else {
        return Err("the effort is text, such as \"high\"".to_owned());
    };
    let (capabilities, at_launch) = adapter::supported(harness);
    if !capabilities.supports(Capability::SetEffort) && !at_launch.effort {
        let name = harness.name;
        return Err(format!("Stead can't choose how much effort {name} makes"));
    }
    check_text(effort, "the effort")?;
    Ok(effort.clone())
}
