//! The Thread options popup (`C-o`, `prefix o`, `/model`, or clicking a statusline chip) and
//! `Shift-Tab` mode cycling.
//!
//! Options are filtered by the Thread's live capabilities (or all offered before a session has
//! reported capabilities) and by `offered_model_options` from the Thread's index record, with no
//! option id hardcoded anywhere in the TUI. Model and effort choices come from the shared
//! `model_list` cache in `new_thread.rs`.

use std::collections::BTreeMap;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use stead_protocol::request::RequestBody;
use stead_protocol::thread::{AccessLevel, ModelOption, ModelOptionValue, ThreadOptions};

use super::index::ThreadRecord;
use super::popup::{Choice, Popup, rank};
use super::{App, Effect, ViewState};
use crate::config::SegmentName;
use crate::text::one_line;

/// Live capability names matching `stead_harness::Capability` serde values.
const CAP_SET_MODEL: &str = "set_model";
const CAP_SET_EFFORT: &str = "set_effort";
const CAP_PLAN_MODE: &str = "plan_mode";
const CAP_SUPERVISED: &str = "supervised_access";
const CAP_AUTO_ACCEPT_EDITS: &str = "auto_accept_edits_access";
const CAP_AUTO: &str = "auto_access";
const CAP_FULL_ACCESS: &str = "full_access";

/// A selectable row inside the Thread options popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ThreadOptionField {
    Profile,
    Model,
    /// A [`ModelOption`] from `offered_model_options`, addressed strictly by its id.
    ModelOption(String),
    Effort,
    AccessLevel,
    PlanMode,
}

/// Active sub-editor inside the Thread options popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OptionEditor {
    Profile {
        query: String,
        selected: usize,
    },
    Model {
        query: String,
        selected: usize,
    },
    Effort {
        query: String,
        selected: usize,
        free_text: bool,
    },
    ModelOptionChoice {
        id: String,
        selected: usize,
    },
    AccessLevel {
        selected: usize,
    },
}

/// Open state of the Thread options popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ThreadOptionsState {
    pub(crate) focused: ThreadOptionField,
    pub(crate) editing: Option<OptionEditor>,
}

/// Click target inside the Thread options popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ThreadOptionHit {
    Row(ThreadOptionField),
    Choice(usize),
}

/// Human-readable label for an [`AccessLevel`].
pub(crate) fn access_level_label(level: AccessLevel) -> &'static str {
    match level {
        AccessLevel::Supervised => "supervised",
        AccessLevel::AutoAcceptEdits => "accept edits",
        AccessLevel::Auto => "auto",
        AccessLevel::FullAccess => "full access",
    }
}

/// Capability name required for `level` when live capabilities are reported.
fn access_level_capability(level: AccessLevel) -> &'static str {
    match level {
        AccessLevel::Supervised => CAP_SUPERVISED,
        AccessLevel::AutoAcceptEdits => CAP_AUTO_ACCEPT_EDITS,
        AccessLevel::Auto => CAP_AUTO,
        AccessLevel::FullAccess => CAP_FULL_ACCESS,
    }
}

/// Whether `capability` is allowed by `record.capabilities` (all allowed before a session starts).
pub(crate) fn supports_capability(record: &ThreadRecord, capability: &str) -> bool {
    record.capabilities.is_empty() || record.capabilities.iter().any(|cap| cap == capability)
}

/// Returns the supported [`AccessLevel`]s for `record` in display order.
pub(crate) fn supported_access_levels(record: &ThreadRecord) -> Vec<AccessLevel> {
    [
        AccessLevel::Supervised,
        AccessLevel::AutoAcceptEdits,
        AccessLevel::Auto,
        AccessLevel::FullAccess,
    ]
    .into_iter()
    .filter(|level| supports_capability(record, access_level_capability(*level)))
    .collect()
}

/// Whether an option has the `speed` category (never matched by option id).
pub(crate) fn is_speed_option(option: &ModelOption) -> bool {
    option.category.as_deref() == Some("speed")
}

/// Returns the visible rows of the Thread options popup in display order:
/// `Profile`, `Model`, speed model option(s), `Effort`, remaining model option(s),
/// `AccessLevel`, `PlanMode`.
pub(crate) fn thread_option_fields(view: &ViewState<'_>) -> Vec<ThreadOptionField> {
    let Some((_, record)) = view.open_thread_record() else {
        return Vec::new();
    };
    let mut fields = vec![ThreadOptionField::Profile];
    if supports_capability(record, CAP_SET_MODEL) {
        fields.push(ThreadOptionField::Model);
    }
    for option in &record.offered_model_options {
        if is_speed_option(option) {
            fields.push(ThreadOptionField::ModelOption(option.id.clone()));
        }
    }
    if supports_capability(record, CAP_SET_EFFORT) {
        let no_efforts = matches!(effort_levels(view), Some([]))
            && record.effort.as_deref().is_none_or(|e| e.trim().is_empty());
        if !no_efforts {
            fields.push(ThreadOptionField::Effort);
        }
    }
    for option in &record.offered_model_options {
        if !is_speed_option(option) {
            fields.push(ThreadOptionField::ModelOption(option.id.clone()));
        }
    }
    if !supported_access_levels(record).is_empty() {
        fields.push(ThreadOptionField::AccessLevel);
    }
    if supports_capability(record, CAP_PLAN_MODE) {
        fields.push(ThreadOptionField::PlanMode);
    }
    fields
}

/// Returns the known effort levels for the open Thread's active (or default) model, if known.
pub(crate) fn effort_levels<'a>(view: &'a ViewState<'a>) -> Option<&'a [String]> {
    let (_, record) = view.open_thread_record()?;
    let model_id = record
        .model
        .as_deref()
        .filter(|m| !m.trim().is_empty())
        .or_else(|| view.default_model_id())?;
    view.model_info(model_id)?.effort_levels.as_deref()
}

/// Default effort reported by `model_list` for the open Thread's active (or default) model.
pub(crate) fn default_effort<'a>(view: &'a ViewState<'a>) -> Option<&'a str> {
    let (_, record) = view.open_thread_record()?;
    let model_id = record
        .model
        .as_deref()
        .filter(|m| !m.trim().is_empty())
        .or_else(|| view.default_model_id())?;
    view.model_info(model_id)?.default_effort.as_deref()
}

/// Returns enabled profile slugs matching `query` (keeping the Thread's current profile visible).
pub(crate) fn profile_candidates(view: &ViewState<'_>, query: &str) -> Vec<String> {
    let current = view
        .open_thread_record()
        .map(|(_, record)| record.profile.as_str())
        .unwrap_or_default();
    let trimmed = query.trim();
    let mut items: Vec<(u8, String)> = Vec::new();
    let mut seen_current = false;
    for (harness, profile) in view.settings.enabled_profiles() {
        if profile.slug == current {
            seen_current = true;
        }
        if trimmed.is_empty() {
            items.push((0, profile.slug.clone()));
            continue;
        }
        let haystack = profile
            .name
            .as_deref()
            .filter(|n| !n.trim().is_empty())
            .map(|n| format!("{} {n} {harness}", profile.slug))
            .unwrap_or_else(|| format!("{} {harness}", profile.slug));
        if let Some(score) = rank(&haystack, trimmed) {
            items.push((score, profile.slug.clone()));
        }
    }
    if !seen_current
        && !current.is_empty()
        && (trimmed.is_empty() || rank(current, trimmed).is_some())
    {
        items.push((0, current.to_owned()));
    }
    if !trimmed.is_empty() {
        items.sort_by_key(|(score, _)| *score);
    }
    items.into_iter().map(|(_, slug)| slug).collect()
}

/// Warnings shown when switching from `current_slug` to `target_slug`.
pub(crate) fn profile_switch_warnings(
    view: &ViewState<'_>,
    current_slug: &str,
    target_slug: &str,
) -> Vec<&'static str> {
    if current_slug == target_slug {
        return Vec::new();
    }
    let Some((current_harness, current_profile)) = view.settings.profile_details(current_slug)
    else {
        return Vec::new();
    };
    let Some((target_harness, target_profile)) = view.settings.profile_details(target_slug) else {
        return Vec::new();
    };
    let different_harness = current_harness.id != target_harness.id;
    let different_continuation = different_harness
        || matches!(
            (
                current_profile.continuation_key.as_deref(),
                target_profile.continuation_key.as_deref(),
            ),
            (Some(a), Some(b)) if a != b
        );
    let different_billing = matches!(
        (
            current_profile.billing_account.as_deref(),
            target_profile.billing_account.as_deref(),
        ),
        (Some(a), Some(b)) if a != b
    );

    let mut warnings = Vec::new();
    if different_continuation {
        warnings.push("Continues by Handoff (different Continuation key).");
    }
    if different_harness {
        warnings.push("Drops model, effort and model options (different Harness).");
    }
    if different_billing {
        warnings.push("Drops speed (different billing account).");
    }
    warnings
}

/// Effort choices filtered by `query`, offering a typed custom value when `free_text` is true.
pub(crate) fn effort_choices(view: &ViewState<'_>, query: &str, free_text: bool) -> Vec<String> {
    let trimmed = query.trim();
    if free_text {
        return if trimmed.is_empty() {
            vec![String::new()]
        } else {
            vec![trimmed.to_owned()]
        };
    }
    let Some(levels) = effort_levels(view) else {
        return if trimmed.is_empty() {
            vec![String::new()]
        } else {
            vec![trimmed.to_owned()]
        };
    };
    let mut out = Vec::new();
    if trimmed.is_empty() {
        out.push(String::new());
    }
    let mut ranked: Vec<(u8, String)> = levels
        .iter()
        .filter_map(|level| {
            if trimmed.is_empty() {
                Some((0, level.clone()))
            } else {
                Some((rank(level, trimmed)?, level.clone()))
            }
        })
        .collect();
    if !trimmed.is_empty() {
        ranked.sort_by_key(|(score, _)| *score);
    }
    out.extend(ranked.into_iter().map(|(_, level)| level));
    out
}

/// Formats a [`ModelOptionValue`] using the option's declared choice names when available.
pub(crate) fn format_option_value(option: &ModelOption, value: &ModelOptionValue) -> String {
    match value {
        ModelOptionValue::Switch(true) => "on".to_owned(),
        ModelOptionValue::Switch(false) => "off".to_owned(),
        ModelOptionValue::Choice(raw) => option
            .choices
            .iter()
            .find(|choice| choice.value == *raw)
            .map(|choice| one_line(&choice.name))
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| one_line(raw)),
    }
}

/// Computes the next `(access_level, plan_mode)` step for `Shift-Tab`, skipping unsupported modes.
pub(crate) fn next_cycled_mode(record: &ThreadRecord) -> Option<(AccessLevel, bool)> {
    let current = if record.plan_mode {
        2
    } else {
        match record.access_level {
            AccessLevel::Supervised => 0,
            AccessLevel::AutoAcceptEdits => 1,
            AccessLevel::Auto | AccessLevel::FullAccess => 2,
        }
    };
    let candidates = [
        (CAP_SUPERVISED, (AccessLevel::Supervised, false)),
        (CAP_AUTO_ACCEPT_EDITS, (AccessLevel::AutoAcceptEdits, false)),
        (CAP_PLAN_MODE, (record.access_level, true)),
    ];
    for offset in 1..=candidates.len() {
        let (cap, target) = candidates[(current + offset) % candidates.len()];
        if supports_capability(record, cap) {
            if target == (record.access_level, record.plan_mode) {
                return None;
            }
            return Some(target);
        }
    }
    None
}

impl App {
    /// Opens the Thread options popup focused on `preferred` (falling back to the first visible
    /// row when `preferred` is unsupported by live capabilities).
    pub(super) fn open_thread_options(&mut self, preferred: ThreadOptionField) -> Vec<Effect> {
        let Some(profile) = self
            .view()
            .open_thread_record()
            .map(|(_, record)| record.profile.clone())
        else {
            self.inform("No Thread is open".to_owned());
            return Vec::new();
        };
        let fields = thread_option_fields(&self.view());
        let focused = if fields.contains(&preferred) {
            preferred
        } else {
            fields
                .into_iter()
                .next()
                .unwrap_or(ThreadOptionField::Profile)
        };
        self.open_popup(Popup::ThreadOptions(Box::new(ThreadOptionsState {
            focused,
            editing: None,
        })));
        let mut effects = Vec::new();
        effects.extend(self.request_harnesses_if_needed());
        if !profile.is_empty() {
            effects.extend(self.request_model_list_if_needed(profile));
        }
        effects
    }

    /// Maps a clicked statusline segment to the matching Thread options field and opens the popup.
    pub(super) fn open_thread_options_for_segment(&mut self, segment: SegmentName) -> Vec<Effect> {
        let preferred = match segment {
            SegmentName::Model => ThreadOptionField::Model,
            SegmentName::Effort => ThreadOptionField::Effort,
            SegmentName::Options => self
                .view()
                .open_thread_record()
                .and_then(|(_, record)| {
                    record
                        .offered_model_options
                        .iter()
                        .find(|opt| !is_speed_option(opt))
                        .or_else(|| record.offered_model_options.first())
                })
                .map(|opt| ThreadOptionField::ModelOption(opt.id.clone()))
                .unwrap_or(ThreadOptionField::Profile),
            SegmentName::Mode => {
                if self
                    .view()
                    .open_thread_record()
                    .is_some_and(|(_, r)| r.plan_mode)
                {
                    ThreadOptionField::PlanMode
                } else {
                    ThreadOptionField::AccessLevel
                }
            }
            _ => ThreadOptionField::Profile,
        };
        self.open_thread_options(preferred)
    }

    /// Cycles `supervised` -> `accept edits` -> `plan`, skipping unsupported modes.
    pub(super) fn cycle_mode(&mut self) -> Vec<Effect> {
        let view = self.view();
        let Some((thread_id, record)) = view.open_thread_record() else {
            return Vec::new();
        };
        let thread_id = thread_id.clone();
        let Some((access_level, plan_mode)) = next_cycled_mode(record) else {
            return Vec::new();
        };
        let options = ThreadOptions {
            access_level: (access_level != record.access_level).then_some(access_level),
            plan_mode: (plan_mode != record.plan_mode).then_some(plan_mode),
            ..ThreadOptions::default()
        };
        vec![Effect::Request(RequestBody::ThreadSetOptions {
            thread_id,
            options,
            on_background_work: None,
        })]
    }

    /// Handles moving selection inside `Popup::ThreadOptions` by `by` rows.
    pub(super) fn move_in_thread_options(&mut self, by: isize) {
        let view = self.view();
        let Some(Popup::ThreadOptions(state)) = self.popup.as_ref() else {
            return;
        };
        let moved = |at: usize, len: usize| {
            let last = len.saturating_sub(1);
            at.saturating_add_signed(by).min(last)
        };
        match &state.editing {
            None => {
                let fields = thread_option_fields(&view);
                if fields.is_empty() {
                    return;
                }
                let at = fields
                    .iter()
                    .position(|field| *field == state.focused)
                    .unwrap_or(0);
                let next = fields[moved(at, fields.len())].clone();
                if let Some(Popup::ThreadOptions(state)) = &mut self.popup {
                    state.focused = next;
                }
            }
            Some(OptionEditor::Profile { query, selected }) => {
                let len = profile_candidates(&view, query).len();
                let next = moved(*selected, len);
                if let Some(Popup::ThreadOptions(state)) = &mut self.popup
                    && let Some(OptionEditor::Profile { selected, .. }) = &mut state.editing
                {
                    *selected = next;
                }
            }
            Some(OptionEditor::Model { query, selected }) => {
                let len = view.model_choices(query).len();
                let next = moved(*selected, len);
                if let Some(Popup::ThreadOptions(state)) = &mut self.popup
                    && let Some(OptionEditor::Model { selected, .. }) = &mut state.editing
                {
                    *selected = next;
                }
            }
            Some(OptionEditor::Effort {
                query,
                selected,
                free_text,
            }) => {
                let len = effort_choices(&view, query, *free_text).len();
                let next = moved(*selected, len);
                if let Some(Popup::ThreadOptions(state)) = &mut self.popup
                    && let Some(OptionEditor::Effort { selected, .. }) = &mut state.editing
                {
                    *selected = next;
                }
            }
            Some(OptionEditor::ModelOptionChoice { id, selected }) => {
                let len = view
                    .open_thread_record()
                    .and_then(|(_, r)| r.offered_model_options.iter().find(|o| o.id == *id))
                    .map_or(0, |o| o.choices.len());
                let next = moved(*selected, len);
                if let Some(Popup::ThreadOptions(state)) = &mut self.popup
                    && let Some(OptionEditor::ModelOptionChoice { selected, .. }) =
                        &mut state.editing
                {
                    *selected = next;
                }
            }
            Some(OptionEditor::AccessLevel { selected }) => {
                let len = view
                    .open_thread_record()
                    .map_or(0, |(_, r)| supported_access_levels(r).len());
                let next = moved(*selected, len);
                if let Some(Popup::ThreadOptions(state)) = &mut self.popup
                    && let Some(OptionEditor::AccessLevel { selected }) = &mut state.editing
                {
                    *selected = next;
                }
            }
        }
    }

    /// Handles `Enter` inside `Popup::ThreadOptions`.
    pub(super) fn confirm_thread_option(&mut self) -> Vec<Effect> {
        let Some(Popup::ThreadOptions(state)) = self.popup.clone() else {
            return Vec::new();
        };
        match state.editing {
            None => self.activate_thread_option_field(state.focused),
            Some(editor) => self.confirm_thread_option_editor(editor),
        }
    }

    /// Closes the active sub-editor, or closes the Thread options popup if none is open.
    pub(super) fn leave_thread_options(&mut self) {
        if let Some(Popup::ThreadOptions(state)) = &mut self.popup
            && state.editing.is_some()
        {
            state.editing = None;
            return;
        }
        self.close_popup();
    }

    /// Handles unbound keys inside `Popup::ThreadOptions`.
    pub(super) fn thread_options_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let control = key.modifiers == KeyModifiers::CONTROL;
        let typed = match key.code {
            KeyCode::Char(ch)
                if matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) =>
            {
                Some(ch)
            }
            _ => None,
        };
        if control && key.code == KeyCode::Char('c') {
            self.leave_thread_options();
            return Vec::new();
        }
        let is_editing = matches!(
            self.popup.as_ref(),
            Some(Popup::ThreadOptions(state)) if state.editing.is_some()
        );
        if !is_editing {
            match (key.code, typed) {
                (_, Some('j')) => self.move_in_thread_options(1),
                (_, Some('k')) => self.move_in_thread_options(-1),
                (KeyCode::Left, _) => return self.step_focused_thread_option(true),
                (KeyCode::Right, _) | (_, Some(' ')) => {
                    return self.step_focused_thread_option(false);
                }
                _ => {}
            }
            return Vec::new();
        }
        let Some(Popup::ThreadOptions(state)) = &mut self.popup else {
            return Vec::new();
        };
        match &mut state.editing {
            Some(OptionEditor::Profile { query, selected })
            | Some(OptionEditor::Model { query, selected })
            | Some(OptionEditor::Effort {
                query, selected, ..
            }) => match (key.code, typed) {
                (KeyCode::Char('u'), _) if control => {
                    query.clear();
                    *selected = 0;
                }
                (KeyCode::Backspace, _) => {
                    query.pop();
                    *selected = 0;
                }
                (_, Some(ch)) => {
                    query.push(ch);
                    *selected = 0;
                }
                _ => {}
            },
            Some(OptionEditor::ModelOptionChoice { .. } | OptionEditor::AccessLevel { .. }) => {
                match typed {
                    Some('j') => self.move_in_thread_options(1),
                    Some('k') => self.move_in_thread_options(-1),
                    _ => {}
                }
            }
            None => {}
        }
        Vec::new()
    }

    /// Handles mouse clicks inside `Popup::ThreadOptions`.
    pub(super) fn click_thread_option(&mut self, hit: ThreadOptionHit) -> Vec<Effect> {
        match hit {
            ThreadOptionHit::Row(field) => {
                if let Some(Popup::ThreadOptions(state)) = &mut self.popup {
                    state.focused = field.clone();
                    state.editing = None;
                }
                self.activate_thread_option_field(field)
            }
            ThreadOptionHit::Choice(index) => {
                let Some(Popup::ThreadOptions(state)) = &mut self.popup else {
                    return Vec::new();
                };
                match &mut state.editing {
                    Some(
                        OptionEditor::Profile { selected, .. }
                        | OptionEditor::Model { selected, .. }
                        | OptionEditor::Effort { selected, .. }
                        | OptionEditor::ModelOptionChoice { selected, .. }
                        | OptionEditor::AccessLevel { selected },
                    ) => *selected = index,
                    None => return Vec::new(),
                }
                self.confirm_thread_option()
            }
        }
    }

    /// Handles pasted text into an active text-filtering sub-editor inside `Popup::ThreadOptions`.
    pub(super) fn paste_in_thread_options(&mut self, text: &str) {
        let Some(Popup::ThreadOptions(state)) = &mut self.popup else {
            return;
        };
        if let Some(
            OptionEditor::Profile { query, selected }
            | OptionEditor::Model { query, selected }
            | OptionEditor::Effort {
                query, selected, ..
            },
        ) = &mut state.editing
        {
            query.push_str(one_line(text).trim());
            *selected = 0;
        }
    }

    fn activate_thread_option_field(&mut self, field: ThreadOptionField) -> Vec<Effect> {
        let view = self.view();
        let Some((thread_id, record)) = view.open_thread_record() else {
            return Vec::new();
        };
        let thread_id = thread_id.clone();
        match field {
            ThreadOptionField::Profile => {
                let selected = profile_candidates(&view, "")
                    .iter()
                    .position(|slug| slug == &record.profile)
                    .unwrap_or(0);
                if let Some(Popup::ThreadOptions(state)) = &mut self.popup {
                    state.editing = Some(OptionEditor::Profile {
                        query: String::new(),
                        selected,
                    });
                }
                self.request_harnesses_if_needed().into_iter().collect()
            }
            ThreadOptionField::Model => {
                let profile = record.profile.clone();
                let current = record.model.as_deref().unwrap_or_default();
                let selected = view
                    .model_choices("")
                    .iter()
                    .position(|choice| matches!(choice, Choice::Model(id) if id == current))
                    .unwrap_or(0);
                if let Some(Popup::ThreadOptions(state)) = &mut self.popup {
                    state.editing = Some(OptionEditor::Model {
                        query: String::new(),
                        selected,
                    });
                }
                self.request_model_list_if_needed(profile)
                    .into_iter()
                    .collect()
            }
            ThreadOptionField::Effort => {
                let profile = record.profile.clone();
                let levels = effort_levels(&view);
                if matches!(levels, Some([])) && record.effort.is_none() {
                    self.inform("This model takes no effort level".to_owned());
                    return Vec::new();
                }
                let free_text = levels.is_none();
                let current = record.effort.as_deref().unwrap_or_default().to_owned();
                let selected = if free_text {
                    0
                } else {
                    effort_choices(&view, "", false)
                        .iter()
                        .position(|level| level == &current)
                        .unwrap_or(0)
                };
                if let Some(Popup::ThreadOptions(state)) = &mut self.popup {
                    state.editing = Some(OptionEditor::Effort {
                        query: if free_text { current } else { String::new() },
                        selected,
                        free_text,
                    });
                }
                self.request_model_list_if_needed(profile)
                    .into_iter()
                    .collect()
            }
            ThreadOptionField::ModelOption(id) => {
                let Some(option) = record
                    .offered_model_options
                    .iter()
                    .find(|opt| opt.id == id)
                    .cloned()
                else {
                    return Vec::new();
                };
                if option.choices.is_empty() {
                    let current = record
                        .model_options
                        .get(&id)
                        .or(option.value.as_ref())
                        .is_some_and(|v| matches!(v, ModelOptionValue::Switch(true)));
                    let mut map = BTreeMap::new();
                    map.insert(id, Some(ModelOptionValue::Switch(!current)));
                    vec![Effect::Request(RequestBody::ThreadSetOptions {
                        thread_id,
                        options: ThreadOptions {
                            model_options: map,
                            ..ThreadOptions::default()
                        },
                        on_background_work: None,
                    })]
                } else {
                    let current = record.model_options.get(&id).or(option.value.as_ref());
                    let selected = match current {
                        Some(ModelOptionValue::Choice(val)) => option
                            .choices
                            .iter()
                            .position(|choice| choice.value == *val)
                            .unwrap_or(0),
                        _ => 0,
                    };
                    if let Some(Popup::ThreadOptions(state)) = &mut self.popup {
                        state.editing = Some(OptionEditor::ModelOptionChoice { id, selected });
                    }
                    Vec::new()
                }
            }
            ThreadOptionField::AccessLevel => {
                let levels = supported_access_levels(record);
                if levels.is_empty() {
                    return Vec::new();
                }
                let selected = levels
                    .iter()
                    .position(|level| *level == record.access_level)
                    .unwrap_or(0);
                if let Some(Popup::ThreadOptions(state)) = &mut self.popup {
                    state.editing = Some(OptionEditor::AccessLevel { selected });
                }
                Vec::new()
            }
            ThreadOptionField::PlanMode => {
                let next = !record.plan_mode;
                vec![Effect::Request(RequestBody::ThreadSetOptions {
                    thread_id,
                    options: ThreadOptions {
                        plan_mode: Some(next),
                        ..ThreadOptions::default()
                    },
                    on_background_work: None,
                })]
            }
        }
    }

    fn step_focused_thread_option(&mut self, back: bool) -> Vec<Effect> {
        let Some(Popup::ThreadOptions(state)) = self.popup.clone() else {
            return Vec::new();
        };
        let view = self.view();
        let Some((thread_id, record)) = view.open_thread_record() else {
            return Vec::new();
        };
        let thread_id = thread_id.clone();
        match state.focused {
            ThreadOptionField::PlanMode => self.activate_thread_option_field(state.focused),
            ThreadOptionField::ModelOption(id) => {
                let Some(option) = record.offered_model_options.iter().find(|opt| opt.id == id)
                else {
                    return Vec::new();
                };
                if option.choices.is_empty() {
                    return self.activate_thread_option_field(ThreadOptionField::ModelOption(id));
                }
                let len = option.choices.len();
                let current = record.model_options.get(&id).or(option.value.as_ref());
                let at = match current {
                    Some(ModelOptionValue::Choice(val)) => option
                        .choices
                        .iter()
                        .position(|choice| choice.value == *val)
                        .unwrap_or(0),
                    _ => 0,
                };
                let next = if back {
                    (at + len - 1) % len
                } else {
                    (at + 1) % len
                };
                let mut map = BTreeMap::new();
                map.insert(
                    id,
                    Some(ModelOptionValue::Choice(option.choices[next].value.clone())),
                );
                vec![Effect::Request(RequestBody::ThreadSetOptions {
                    thread_id,
                    options: ThreadOptions {
                        model_options: map,
                        ..ThreadOptions::default()
                    },
                    on_background_work: None,
                })]
            }
            ThreadOptionField::AccessLevel => {
                let levels = supported_access_levels(record);
                if levels.len() < 2 {
                    return Vec::new();
                }
                let at = levels
                    .iter()
                    .position(|level| *level == record.access_level)
                    .unwrap_or(0);
                let len = levels.len();
                let next = if back {
                    (at + len - 1) % len
                } else {
                    (at + 1) % len
                };
                vec![Effect::Request(RequestBody::ThreadSetOptions {
                    thread_id,
                    options: ThreadOptions {
                        access_level: Some(levels[next]),
                        ..ThreadOptions::default()
                    },
                    on_background_work: None,
                })]
            }
            _ => Vec::new(),
        }
    }

    fn confirm_thread_option_editor(&mut self, editor: OptionEditor) -> Vec<Effect> {
        let view = self.view();
        let Some((thread_id, record)) = view.open_thread_record() else {
            return Vec::new();
        };
        let thread_id = thread_id.clone();
        let close_editor = |app: &mut App| {
            if let Some(Popup::ThreadOptions(state)) = &mut app.popup {
                state.editing = None;
            }
        };
        match editor {
            OptionEditor::Profile { query, selected } => {
                let candidates = profile_candidates(&view, &query);
                let Some(slug) = candidates
                    .get(selected.min(candidates.len().saturating_sub(1)))
                    .cloned()
                else {
                    return Vec::new();
                };
                let is_same = slug == record.profile;
                close_editor(self);
                if is_same {
                    return Vec::new();
                }
                let mut effects = vec![Effect::Request(RequestBody::ThreadSetOptions {
                    thread_id,
                    options: ThreadOptions {
                        profile: Some(slug.clone()),
                        ..ThreadOptions::default()
                    },
                    on_background_work: None,
                })];
                effects.extend(self.request_model_list_if_needed(slug));
                effects
            }
            OptionEditor::Model { query, selected } => {
                let choices = view.model_choices(&query);
                let Some(choice) = choices.get(selected.min(choices.len().saturating_sub(1)))
                else {
                    return Vec::new();
                };
                let model = match choice {
                    Choice::Model(id) | Choice::ModelCustom(id) => id.clone(),
                    _ => return Vec::new(),
                };
                close_editor(self);
                vec![Effect::Request(RequestBody::ThreadSetOptions {
                    thread_id,
                    options: ThreadOptions {
                        model: Some(model),
                        ..ThreadOptions::default()
                    },
                    on_background_work: None,
                })]
            }
            OptionEditor::Effort {
                query,
                selected,
                free_text,
            } => {
                let effort = if free_text {
                    query.trim().to_owned()
                } else {
                    let choices = effort_choices(&view, &query, false);
                    let Some(chosen) = choices
                        .get(selected.min(choices.len().saturating_sub(1)))
                        .cloned()
                    else {
                        return Vec::new();
                    };
                    chosen
                };
                close_editor(self);
                vec![Effect::Request(RequestBody::ThreadSetOptions {
                    thread_id,
                    options: ThreadOptions {
                        effort: Some(effort),
                        ..ThreadOptions::default()
                    },
                    on_background_work: None,
                })]
            }
            OptionEditor::ModelOptionChoice { id, selected } => {
                let Some(option) = record.offered_model_options.iter().find(|opt| opt.id == id)
                else {
                    close_editor(self);
                    return Vec::new();
                };
                let Some(choice) = option
                    .choices
                    .get(selected.min(option.choices.len().saturating_sub(1)))
                else {
                    return Vec::new();
                };
                let value = ModelOptionValue::Choice(choice.value.clone());
                close_editor(self);
                let mut map = BTreeMap::new();
                map.insert(id, Some(value));
                vec![Effect::Request(RequestBody::ThreadSetOptions {
                    thread_id,
                    options: ThreadOptions {
                        model_options: map,
                        ..ThreadOptions::default()
                    },
                    on_background_work: None,
                })]
            }
            OptionEditor::AccessLevel { selected } => {
                let levels = supported_access_levels(record);
                let Some(&level) = levels.get(selected.min(levels.len().saturating_sub(1))) else {
                    return Vec::new();
                };
                close_editor(self);
                vec![Effect::Request(RequestBody::ThreadSetOptions {
                    thread_id,
                    options: ThreadOptions {
                        access_level: Some(level),
                        ..ThreadOptions::default()
                    },
                    on_background_work: None,
                })]
            }
        }
    }
}
