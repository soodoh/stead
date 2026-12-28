//! What Steady knows about the model options of a Harness: the ones it can offer, the values they
//! take, and which of them change the speed.
//!
//! A session's last [`Report`] counts while the Thread still runs on the profile and model that it
//! is for. Until then, and after that, there is only what the adapter
//! [declares](stead_harness::Adapter::model_options), which may be nothing: a value is then kept
//! as it is, and [takes its form](accept) once a session has said what the option is.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use stead_harness::{
    Capability, DeclaredModelOptions, Harness, ModelOption, ModelOptionValue as HarnessValue,
    ReportedModelOption,
};
use stead_protocol::thread::{
    self as wire, MAX_MODEL_OPTIONS, MAX_OPTION_LEN, ModelOptionValue, Thread,
};
use stead_protocol::thread_log::NoticeLevel;

use crate::harnesses::adapter;
use crate::mapper::{AskedOption, ModelOptionsUpdate, OptionsState};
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

    /// Whether a session is sure to say which options it offers before its first Turn, some of which
    /// change the speed.
    pub fn declares_speed(&self) -> bool {
        let declared = declared_options(&self.declared).unwrap_or_default();
        declared.into_iter().any(ModelOption::is_speed)
    }

    /// What a new process for `thread` is launched with, where its Harness takes options then: what
    /// the Thread chose, and standard for every speed that it didn't. A Harness may otherwise start
    /// with a faster one by itself, and couldn't set it back.
    pub fn at_launch(&self, thread: &Thread) -> BTreeMap<String, HarnessValue> {
        let known: Vec<&ModelOption> = match self.report_for(thread) {
            Some(report) => report.options.iter().map(|it| &it.option).collect(),
            None => declared_options(&self.declared).unwrap_or_default(),
        };
        let speeds = known.into_iter().filter(|option| option.is_speed());
        let mut options: BTreeMap<_, _> = speeds
            .map(|option| (option.id.clone(), option.standard()))
            .collect();
        let chosen = thread.model_options.iter();
        options.extend(chosen.map(|(id, value)| (id.clone(), to_harness(value))));
        options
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

/// How a speed can be set back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetBackBy {
    /// The Harness changes it while it runs.
    Command,
    /// The Harness takes it only at launch, so another process does.
    Replacement,
    /// Nothing can.
    Nothing,
}

/// What a report is held against.
pub struct Situation<'a> {
    /// The Harness's name.
    pub harness: &'a str,
    /// The model that the report is about, if that is known.
    pub model: Option<&'a str>,
    /// How a speed can be set back.
    pub set_back_by: SetBackBy,
    /// What the Thread chose.
    pub chosen: &'a mut Chosen,
    /// What the process runs with. An option that differs from what the Thread chose waits for the
    /// next process, and is left alone.
    pub runs_with: &'a mut Chosen,
}

/// What comes of a report, apart from what it changes itself.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Settled {
    /// What the user is told.
    pub notices: Vec<(NoticeLevel, String)>,
    /// The speeds that the Harness is asked to set back.
    pub set_back: Vec<AskedOption>,
}

/// Brings what the Thread chose, and what its process runs with, in line with what the Harness says
/// is in force. The report gets the reasons why a chosen option is held back.
///
/// A Thread only runs faster than standard if it says so. Any other change that the Harness makes
/// by itself is the Thread's from then on, and one that it was asked for and didn't make is held
/// back.
pub fn settle(
    update: &mut ModelOptionsUpdate,
    state: &mut OptionsState,
    situation: Situation<'_>,
) -> Settled {
    let Situation {
        harness,
        model,
        set_back_by,
        chosen,
        runs_with,
    } = situation;
    let mut settled = Settled::default();
    let mut tell = |level, text| settled.notices.push((level, text));

    let is_offered = |id: &str| update.options.iter().any(|it| it.option.id == id);
    let gone = chosen
        .iter()
        .filter(|(id, value)| !is_offered(id) && runs_with.get(*id) == Some(*value));
    let gone: Vec<String> = gone.map(|(id, _)| id.clone()).collect();
    for id in gone {
        chosen.remove(&id);
        runs_with.remove(&id);
        state.noticed.remove(&id);
        let model = model.map_or("The current model".to_owned(), |it| {
            format!("The model `{it}`")
        });
        let text =
            format!("{model} doesn't offer the option `{id}`, so the Thread no longer has it.");
        tell(NoticeLevel::Info, text);
    }

    let ModelOptionsUpdate {
        options,
        is_answer,
        answered,
        unsettled,
        changed,
    } = update;
    for ReportedModelOption {
        option,
        value,
        held_back,
    } in options
    {
        let id = &option.id;
        if runs_with.get(id) != chosen.get(id) || unsettled.contains(id) {
            continue;
        }
        let wanted = chosen.get(id).map(to_harness);
        let asked = answered.iter().rfind(|asked| asked.option == *id);
        let standard = option.standard();
        let now = show(value);
        if option.is_speed() && *value != standard && Some(&*value) != wanted.as_ref() {
            if state.refused.get(id) == Some(value) {
                continue;
            }
            let is_refused = match set_back_by {
                SetBackBy::Command => asked.is_some_and(|asked| asked.value == standard),
                // It was launched with what it should have.
                SetBackBy::Replacement => asked.is_some(),
                SetBackBy::Nothing => true,
            };
            if is_refused {
                state.refused.insert(id.clone(), value.clone());
                let text = format!(
                    "{harness} didn't set the speed option `{id}` back, which the Thread didn't \
                     choose. It still runs at {now}, which can cost more."
                );
                tell(NoticeLevel::Warning, text);
                continue;
            }
            // Where it was just asked for what the Thread chose, that is no use again.
            let target = wanted.filter(|wanted| asked.is_none_or(|asked| asked.value != *wanted));
            let target = target.unwrap_or(standard);
            if set_back_by == SetBackBy::Command {
                settled.set_back.push(AskedOption {
                    option: id.clone(),
                    value: target,
                    instead_of: Some(value.clone()),
                });
            } else {
                // It differs from what the Thread chose now, which replaces the process.
                runs_with.insert(id.clone(), to_wire(value.clone()));
                state.is_replaced_for_speed = true;
                tell(NoticeLevel::Info, set_back(harness, id, value, &target));
            }
            continue;
        }
        state.refused.remove(id);
        if let Some(instead_of) = asked.and_then(|asked| asked.instead_of.as_ref()) {
            tell(NoticeLevel::Info, set_back(harness, id, instead_of, value));
        }
        let is_changed = changed.contains(id);
        let takes_over = match &wanted {
            Some(wanted) if wanted == value => {
                *held_back = None;
                state.noticed.remove(id);
                false
            }
            Some(_) => {
                let not_applied = format!("{harness} didn't apply it");
                let is_known = !is_changed && state.noticed.get(id) == Some(&not_applied);
                if held_back.is_none() && (*is_answer || is_known) {
                    *held_back = Some(not_applied);
                }
                if let Some(reason) = held_back
                    && state.noticed.insert(id.clone(), reason.clone()).as_ref() != Some(reason)
                {
                    let reason = reason.trim_end_matches('.');
                    let text = format!("The option `{id}` is held back at {now}: {reason}.");
                    tell(NoticeLevel::Warning, text);
                }
                held_back.is_none()
            }
            None => {
                state.noticed.remove(id);
                !*is_answer && is_changed && chosen.len() < MAX_MODEL_OPTIONS
            }
        };
        let taken = to_wire(value.clone());
        if takes_over && check_form(id, Some(&taken)).is_ok() {
            state.noticed.remove(id);
            chosen.insert(id.clone(), taken.clone());
            runs_with.insert(id.clone(), taken);
            if option.is_speed() {
                let text = format!(
                    "{harness} changed the speed option `{id}` to {now}, and the Thread goes on with \
                     that."
                );
                tell(NoticeLevel::Info, text);
            }
        }
    }
    settled
}

/// What the user is told of a speed that is set back.
fn set_back(harness: &str, id: &str, from: &HarnessValue, to: &HarnessValue) -> String {
    let (from, to) = (show(from), show(to));
    format!(
        "{harness} had the speed option `{id}` at {from}, which the Thread didn't choose. Stead set \
         it back to {to}."
    )
}

/// A value, to show in a sentence.
fn show(value: &HarnessValue) -> String {
    match value {
        HarnessValue::Switch(true) => "on".to_owned(),
        HarnessValue::Switch(false) => "off".to_owned(),
        HarnessValue::Choice(text) => format!("{text:?}"),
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
