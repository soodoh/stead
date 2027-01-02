//! The Settings View: the Environment's `steady.toml` and this Device's `config.toml`, as an
//! outline page with seven tabs.
//!
//! - [`schema`] finds the settings in a file's JSON Schema.
//! - [`rows`] shows them, with what each scope has.
//! - [`form`] is what one is edited in.
//! - [`write`](mod@write) makes the edits, each for the version of the file that the user saw.
//!
//! `config.toml` comes with every [`AppInput::Config`](super::AppInput::Config). Steady's file is
//! asked for while the View shows it, and again every [`POLL`], because nothing says when one good
//! version of it has replaced another. The settings-status record says at once when the file is
//! refused, or no longer.

mod form;
mod rows;
mod schema;
mod write;

use serde_json::{Value as Json, json};
use stead_protocol::Timestamp;
use stead_protocol::harness::HarnessInfo;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, ResponseBody};
use stead_protocol::settings::{SettingsRevision, SettingsStatus};
use stead_protocol::terminal::TerminalId;
use toml_edit::Document;

use super::outline::{Held, Outline, TabLabel, Target};
use super::{App, ConnectionState, Effect, Memory, Popup, ViewState};
use crate::config::value::{item_to_json, lookup_json};
use crate::config::{self, ClientState, Config, ProjectKey, Revision, View};
use crate::keymap::{Action, Context};
pub(crate) use form::{Cell, Field, Form, Input};
use rows::{NOT_TOML, Section, What};
use write::Writing;
pub(super) use write::{Base, Purpose};

/// How long after Steady gave the text of its file it is asked for again, in milliseconds.
const POLL: i64 = 2_000;

/// How long Steady gets to take over a change before it is asked for its Harnesses, in
/// milliseconds.
const SETTLE: i64 = 1_000;

/// The keys that had another name once, with it. Steady still reads those, as the registry in
/// `stead-daemon`'s `settings.rs` says. Its schema has only the new ones.
const RENAMED: [([&str; 2], [&str; 2]); 2] = [
    (["settle", "after_days"], ["archive", "after_days"]),
    (["settle", "on_pr_close"], ["archive", "on_pr_close"]),
];

/// A tab of the Settings View.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsTab {
    /// `steady.toml`, but for the other two.
    #[default]
    Environment,
    /// What the open Project overrides.
    Project,
    /// The Harness profiles.
    Profiles,
    /// `[conversation]` in `config.toml`.
    Conversation,
    /// How things look.
    Appearance,
    /// `[keys]`.
    Keys,
    /// The rest of `config.toml`.
    Device,
}

impl SettingsTab {
    /// Every tab, from the left.
    const ALL: [Self; 7] = [
        Self::Environment,
        Self::Project,
        Self::Profiles,
        Self::Conversation,
        Self::Appearance,
        Self::Keys,
        Self::Device,
    ];

    /// What the client state has the open tab under.
    const STATE: &str = "settings";

    fn name(self) -> &'static str {
        match self {
            Self::Environment => "environment",
            Self::Project => "project",
            Self::Profiles => "profiles",
            Self::Conversation => "conversation",
            Self::Appearance => "appearance",
            Self::Keys => "keys",
            Self::Device => "device",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Environment => "Environment",
            Self::Project => "Project",
            Self::Profiles => "Harness profiles",
            Self::Conversation => "Conversation",
            Self::Appearance => "Appearance",
            Self::Keys => "Keys",
            Self::Device => "This Device",
        }
    }

    /// Whether it shows Steady's file, rather than this Device's.
    fn is_steadys(self) -> bool {
        matches!(self, Self::Environment | Self::Project | Self::Profiles)
    }

    /// Whether it has this table or setting at the top of `config.toml`.
    fn has(self, name: &str) -> bool {
        let tab = match name {
            "conversation" => Self::Conversation,
            "harness" | "statusline" | "mode_indicator" | "tabs" => Self::Appearance,
            "keys" => Self::Keys,
            _ => Self::Device,
        };
        tab == self
    }

    /// The tab that was open last.
    fn of(state: &ClientState) -> Self {
        let name = state.page_tabs.get(Self::STATE);
        let tab = name.and_then(|name| Self::ALL.into_iter().find(|tab| tab.name() == name));
        tab.unwrap_or_default()
    }

    /// Remembers that this one is open.
    pub(super) fn turned(self, state: &mut ClientState) {
        let page = Self::STATE.to_owned();
        state.page_tabs.insert(page, self.name().to_owned());
    }
}

/// This Device's `config.toml`.
#[derive(Clone, Debug)]
struct DeviceFile {
    revision: Revision,
    /// What the file has itself, also when it is refused: an edit is made to that. Of a version that
    /// isn't TOML, which can't be edited, it is what the one before had.
    own: Json,
    /// Whether this version is TOML, so that `own` is what it has.
    is_toml: bool,
    /// Every setting as it shows: what is in force, or while the file is refused, what it has over
    /// the defaults.
    all: Json,
}

/// The Environment's `steady.toml`.
#[derive(Clone, Debug)]
struct SteadysFile {
    revision: SettingsRevision,
    text: String,
    /// What the last version that is TOML has. Until one was read, it isn't known what is set.
    own: Option<Json>,
    /// Whether this version is, so that `own` is what it has.
    is_toml: bool,
    /// Whether `revision` is from an edit whose text hasn't come yet.
    is_behind: bool,
}

/// Its schema, in the parts that the tabs show.
#[derive(Clone, Debug)]
struct SteadysSchema {
    environment: Json,
    project: Json,
    profile: Json,
}

/// Which of the requests that the View makes by itself Steady hasn't answered.
#[derive(Clone, Copy, Debug, Default)]
struct Asked {
    schema: bool,
    text: bool,
    harnesses: bool,
}

/// The state of the Settings View.
#[derive(Debug)]
pub(crate) struct Settings {
    device_schema: Json,
    device_default: Json,
    device: DeviceFile,
    schema: Option<SteadysSchema>,
    steadys: Option<SteadysFile>,
    /// What is wrong with the `steady.toml` on disk.
    refusal: Option<String>,
    /// Why Steady can't give its settings, which it isn't asked for again then.
    failure: Option<String>,
    /// Why the text couldn't be read the last time, which may pass.
    unreadable: Option<String>,
    /// The Harnesses, as of the last answer.
    harnesses: Option<Vec<HarnessInfo>>,
    asked: Asked,
    /// When the text was last answered.
    text_at: Option<Timestamp>,
    is_text_due: bool,
    /// When to ask for the Harnesses again.
    harnesses_due: Option<Timestamp>,
    /// Whether the View showed after the last input.
    was_shown: bool,
    /// The sign-in Terminal that covers the screen.
    signing_in: Option<TerminalId>,
    /// The edit that hasn't been answered.
    writing: Option<Writing>,
    /// How many forms were opened.
    forms: u64,
    /// What is selected in the settings over the conversation.
    over_conversation: Option<Target>,
    /// What a click selected there, until the keys, the wheel or a resize of the screen let go of
    /// it.
    pub(super) held_over_conversation: Option<Held>,
    /// What `sections` was built for: the tab, and the path of the open Project.
    built_for: Option<(SettingsTab, Option<String>)>,
    sections: Vec<Section>,
}

impl Default for Settings {
    fn default() -> Self {
        let schema = config::schema().to_value();
        Self {
            device_schema: schema::inline(&schema, &schema),
            device_default: as_json(&Config::default()),
            device: DeviceFile {
                revision: Revision::MISSING,
                own: json!({}),
                is_toml: true,
                all: as_json(&Config::default()),
            },
            schema: None,
            steadys: None,
            refusal: None,
            failure: None,
            unreadable: None,
            harnesses: None,
            asked: Asked::default(),
            text_at: None,
            is_text_due: false,
            harnesses_due: None,
            was_shown: false,
            signing_in: None,
            writing: None,
            forms: 0,
            over_conversation: None,
            held_over_conversation: None,
            built_for: None,
            sections: Vec::new(),
        }
    }
}

impl Settings {
    /// Enabled Harness profiles paired with their Harness display name, once fetched.
    pub(crate) fn enabled_profiles(
        &self,
    ) -> impl Iterator<Item = (&str, &stead_protocol::harness::HarnessProfileInfo)> {
        self.harnesses
            .as_deref()
            .into_iter()
            .flatten()
            .flat_map(|harness| {
                harness
                    .profiles
                    .iter()
                    .filter(|profile| profile.enabled)
                    .map(move |profile| (harness.name.as_str(), profile))
            })
    }

    /// Whether `HarnessList` has completed with zero enabled profiles.
    pub(crate) fn has_no_enabled_profiles(&self) -> bool {
        self.harnesses.is_some() && self.enabled_profiles().next().is_none()
    }

    /// Harness display name and optional configured profile name for `slug`.
    pub(crate) fn profile_info(&self, slug: &str) -> Option<(&str, Option<&str>)> {
        let (harness, profile) = self.profile_details(slug)?;
        Some((harness.name.as_str(), profile.name.as_deref()))
    }

    /// Full `HarnessInfo` and `HarnessProfileInfo` for `slug`, once `HarnessList` has loaded.
    pub(crate) fn profile_details(
        &self,
        slug: &str,
    ) -> Option<(&HarnessInfo, &stead_protocol::harness::HarnessProfileInfo)> {
        self.harnesses.as_deref()?.iter().find_map(|harness| {
            harness
                .profiles
                .iter()
                .find(|profile| profile.slug == slug)
                .map(|profile| (harness, profile))
        })
    }

    /// The version of `config.toml` that is in force, for an edit of it.
    pub(crate) fn device_revision(&self) -> Revision {
        self.device.revision
    }

    /// Billing account id for `slug` from `HarnessList`, if loaded and reported.
    pub(crate) fn profile_billing_account(&self, slug: &str) -> Option<&str> {
        self.profile_details(slug)?.1.billing_account.as_deref()
    }

    /// Whether a `HarnessList` request is currently in flight.
    pub(crate) fn is_loading_harnesses(&self) -> bool {
        self.asked.harnesses
    }

    pub(super) fn mark_harnesses_requested(&mut self) {
        self.asked.harnesses = true;
        self.harnesses_due = None;
    }

    pub(super) fn steadys_revision(&self) -> Option<SettingsRevision> {
        let file = self.steadys.as_ref()?;
        (!file.is_behind).then(|| file.revision.clone())
    }

    pub(super) fn steadys_roots(&self) -> Option<Vec<Json>> {
        let file = self.steadys.as_ref()?;
        if file.is_behind || !file.is_toml {
            return None;
        }
        let own = file.own.as_ref()?;
        match own.get("projects") {
            None | Some(Json::Null) => Some(Vec::new()),
            Some(Json::Object(projects)) => match projects.get("roots") {
                None => Some(Vec::new()),
                Some(Json::Array(roots)) => Some(roots.clone()),
                Some(_) => None,
            },
            Some(_) => None,
        }
    }

    pub(super) fn steadys_clone_dir(&self) -> Option<String> {
        let file = self.steadys.as_ref()?;
        if file.is_behind || !file.is_toml {
            return None;
        }
        file.own
            .as_ref()?
            .get("project")?
            .get("clone_dir")?
            .as_str()
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
            .map(str::to_owned)
    }

    pub(super) fn is_steadys_text_in_flight(&self) -> bool {
        self.asked.text
    }

    pub(super) fn mark_steadys_text_requested(&mut self) {
        self.asked.text = true;
        self.is_text_due = false;
    }

    pub(super) fn note_written_revision(&mut self, revision: SettingsRevision) {
        self.is_text_due = true;
        if let Some(steadys) = &mut self.steadys {
            steadys.revision = revision;
            steadys.is_behind = true;
        }
    }
}

impl App {
    /// Fetches `HarnessList` if not yet loaded (or empty after an error) and not in flight.
    pub(super) fn request_harnesses_if_needed(&mut self) -> Option<Effect> {
        if self.settings.asked.harnesses
            || self
                .settings
                .harnesses
                .as_deref()
                .is_some_and(|harnesses| !harnesses.is_empty())
        {
            return None;
        }
        self.settings.asked.harnesses = true;
        Some(Effect::Request(RequestBody::HarnessList))
    }
}

fn as_json(config: &Config) -> Json {
    serde_json::to_value(config).expect("the settings are maps with texts for keys")
}

/// `value` with what `file` has in its place, table by table.
fn over(value: &Json, file: &Json) -> Json {
    let (Some(old), Some(new)) = (value.as_object(), file.as_object()) else {
        return file.clone();
    };
    let mut table = old.clone();
    for (name, new) in new {
        let old = old.get(name).unwrap_or(&Json::Null);
        table.insert(name.clone(), over(old, new));
    }
    Json::Object(table)
}

/// What a TOML file has, or nothing if it isn't one.
fn parse(text: &str) -> Option<Json> {
    let document = Document::parse(text.trim_start_matches('\u{feff}')).ok()?;
    item_to_json(document.as_item())
}

/// Whether the settings make this request, and get its answer.
pub(super) fn is_request(body: &RequestBody) -> bool {
    matches!(
        body,
        RequestBody::SettingsSchema
            | RequestBody::SettingsText
            | RequestBody::SettingsEdit { .. }
            | RequestBody::SecretSet { .. }
            | RequestBody::HarnessList
            | RequestBody::ProfileSignIn { .. }
    )
}

/// `after` milliseconds after `now`.
pub(super) fn later(now: Option<Timestamp>, after: i64) -> Option<Timestamp> {
    Timestamp::from_unix_millis(now?.unix_millis() + after)
}

impl SteadysSchema {
    fn new(schema: &Json) -> Self {
        let mut environment = schema::inline(schema, schema);
        // They have tabs of their own.
        let mut take = |pointer: &str, name: &str| {
            let table = environment.pointer_mut(pointer);
            let taken = table.and_then(|it| it.as_object_mut()?.shift_remove(name));
            taken.unwrap_or_default()
        };
        let profiles = take("/properties", "profiles");
        let project = take("/properties/projects", "additionalProperties");
        Self {
            environment,
            project,
            profile: profiles["additionalProperties"].clone(),
        }
    }
}

impl Settings {
    /// Whether Steady's settings have a message queue while a Turn runs, as far as the last text of
    /// them says. By themselves they have it steer.
    pub(super) fn queues_follow_ups(&self) -> bool {
        let own = self.steadys.as_ref().and_then(|file| file.own.as_ref());
        own.is_some_and(|own| own["threads"]["follow_up"] == "queue")
    }
}

impl SteadysFile {
    fn new(revision: SettingsRevision, text: String, before: Option<&Self>) -> Self {
        let own = parse(&text).map(|mut own| {
            rename(&mut own);
            let projects = own["projects"].as_object_mut().into_iter().flatten();
            projects.for_each(|(_, project)| rename(project));
            own
        });
        let is_toml = own.is_some();
        let own = own.or_else(|| before?.own.clone());
        Self {
            revision,
            text,
            own,
            is_toml,
            is_behind: false,
        }
    }

    /// What the file has for this Project.
    fn project(&self, path: &str) -> Option<&Json> {
        self.own.as_ref()?.get("projects")?.get(path)
    }

    fn profiles(&self) -> impl Iterator<Item = (&String, &Json)> {
        let profiles = self.own.as_ref().and_then(|own| own.get("profiles"));
        profiles.and_then(Json::as_object).into_iter().flatten()
    }
}

/// Gives the keys of `table` that have an old name their new one, unless that is there too. As in
/// Steady, it does nothing when something else is where the new one's table would be. Such a file
/// is refused, but still shows.
fn rename(table: &mut Json) {
    for (old, new) in RENAMED {
        let value = lookup_json(table, &old.map(str::to_owned)).cloned();
        let is_there = lookup_json(table, &new.map(str::to_owned)).is_some();
        let Some(value) = value.filter(|_| !is_there) else {
            continue;
        };
        let outer = table.as_object_mut();
        let inner = outer.map(|it| it.entry(new[0]).or_insert_with(|| json!({})));
        if let Some(inner) = inner.and_then(Json::as_object_mut) {
            inner.insert(new[1].to_owned(), value);
        }
    }
}

impl ViewState<'_> {
    /// The tab of the Settings View that is open.
    fn settings_tab(&self) -> SettingsTab {
        SettingsTab::of(self.remembered)
    }

    /// Whether Steady can take an edit or a question now.
    fn reaches_steady(&self) -> bool {
        self.connection == ConnectionState::Connected
    }

    /// The tab whose settings show, which over the conversation are its own.
    fn shown_tab(&self) -> SettingsTab {
        match self.view {
            Some(View::Settings) => self.settings_tab(),
            _ => SettingsTab::Conversation,
        }
    }

    /// The Settings View as it is now.
    pub(super) fn settings_page(&self) -> Outline {
        let tab = self.settings_tab();
        let hint = |action, label| self.hint(Context::Settings, action, label);
        let mut outline = Outline {
            tabs: SettingsTab::ALL
                .map(|tab| TabLabel {
                    name: tab.title().to_owned(),
                    short: tab.title().to_owned(),
                })
                .into(),
            tab: tab as usize,
            groups: self.setting_groups(),
            empty: self.no_settings(tab),
            hints: [
                hint(Action::NextPageTab, "next tab"),
                hint(Action::AddProfile, "add a profile").filter(|_| tab == SettingsTab::Profiles),
            ]
            .into_iter()
            .flatten()
            .collect(),
            // Enter edits, so there is no key for a sheet with the detail, and it stays inline.
            is_narrow: false,
            ..Outline::default()
        };
        let selection = self.page_state.selection.as_ref();
        outline.fold_hints = self.section_hints(&outline, selection);
        self.hint_at_setting(&mut outline, selection, Context::Settings);
        outline
    }

    /// `[conversation]` as it shows over the conversation.
    pub(crate) fn conversation_settings(&self) -> Outline {
        let mut outline = Outline {
            groups: self.setting_groups(),
            held: self.settings.held_over_conversation.clone(),
            ..Outline::default()
        };
        let selection = self.settings.over_conversation.as_ref();
        self.hint_at_setting(&mut outline, selection, Context::Popup);
        outline
    }

    /// What is selected in it.
    pub(crate) fn selected_over_conversation(&self) -> Option<&Target> {
        self.settings.over_conversation.as_ref()
    }

    /// Why there are no settings on `tab`.
    fn no_settings(&self, tab: SettingsTab) -> String {
        let settings = self.settings;
        if tab.is_steadys()
            && let Some(failure) = settings.failure.as_ref().or(settings.unreadable.as_ref())
        {
            return format!("Steady's settings can't be shown: {failure}");
        }
        match tab {
            SettingsTab::Project if self.project_path().is_none() => {
                "All Projects are open. Open one to see its settings.".to_owned()
            }
            tab if tab.is_steadys() && !self.reaches_steady() => {
                "Steady can't be reached.".to_owned()
            }
            // The settings-status record, which says what is wrong, may still be on its way.
            tab if tab.is_steadys() && settings.steadys.as_ref().is_some_and(|it| !it.is_toml) => {
                format!("steady.toml is refused. {NOT_TOML}")
            }
            _ => "Reading steady.toml…".to_owned(),
        }
    }

    /// The repository of the open Project, unless all of them are.
    fn project_path(&self) -> Option<String> {
        match self.project? {
            ProjectKey::All => None,
            ProjectKey::One { project_id, .. } => self.index.project_path(project_id),
        }
    }
}

impl App {
    /// Takes over a version of `config.toml`.
    pub(super) fn device_settings_changed(&mut self, text: &str, revision: Revision) {
        let settings = &mut self.settings;
        settings.device.revision = revision;
        let own = parse(text).filter(|_| revision != Revision::UNREADABLE);
        settings.device.is_toml = own.is_some();
        if let Some(own) = own {
            settings.device.all = if self.config_error.is_none() {
                as_json(&self.loaded.config)
            } else {
                over(&settings.device_default, &own)
            };
            settings.device.own = own;
        }
        settings.built_for = None;
    }

    /// Takes over what the settings-status record says, which is there only while something is
    /// wrong with `steady.toml`.
    pub(super) fn settings_status_changed(&mut self, record: Option<&Json>) {
        let status = record.cloned().map(serde_json::from_value);
        let refusal = status.map(|status| match status {
            Ok(SettingsStatus { line, message, .. }) => match line {
                Some(line) => format!("line {line}: {message}"),
                None => message,
            },
            Err(_) => "Steady refuses it".to_owned(),
        });
        if self.settings.refusal == refusal {
            return;
        }
        // The row that says so may not be on the screen.
        if let Some(refusal) = refusal
            .as_ref()
            .filter(|_| self.view == Some(View::Settings))
        {
            self.fail(format!("steady.toml is refused: {refusal}"));
        }
        let settings = &mut self.settings;
        settings.refusal = refusal;
        settings.is_text_due = true;
        // Steady had its profiles from before while the file was refused.
        if settings.refusal.is_none() {
            settings.harnesses_due = later(self.now, SETTLE);
        }
        settings.built_for = None;
    }

    /// Has Steady asked again for what it couldn't say, now that another one may answer.
    pub(super) fn forget_settings_failure(&mut self) {
        self.settings.failure = None;
        self.settings.unreadable = None;
        self.settings.asked = Asked::default();
        self.settings.is_text_due = true;
        self.settings.built_for = None;
    }

    /// What the settings that show need: a request to Steady, or their rows built again. It is
    /// called after every input.
    pub(super) fn sync_settings(&mut self) -> Vec<Effect> {
        let is_page = self.view == Some(View::Settings);
        let is_over_conversation = self.is_over_conversation();
        let was_shown = std::mem::replace(&mut self.settings.was_shown, is_page);
        if !is_page && !is_over_conversation {
            return Vec::new();
        }
        if is_page && !was_shown {
            self.forget_settings_failure();
            self.settings.harnesses_due = self.now;
        }
        let tab = self.view().shown_tab();
        let effects = self.ask_for_settings(tab);
        let wanted = (tab, self.view().project_path());
        if self.settings.built_for.as_ref() != Some(&wanted) {
            self.settings.sections = self.view().build_sections(tab);
            self.settings.built_for = Some(wanted);
            self.changed = true;
        }
        effects
    }

    /// Whether the conversation's settings are open over it, or a form that goes back to them.
    fn is_over_conversation(&self) -> bool {
        match &self.popup {
            Some(Popup::ConversationSettings) => true,
            Some(Popup::Form(form)) => form.is_over_conversation,
            _ => false,
        }
    }

    fn ask_for_settings(&mut self, tab: SettingsTab) -> Vec<Effect> {
        let now = self.now;
        let is_connected = self.view().reaches_steady();
        let settings = &mut self.settings;
        if !tab.is_steadys() || !is_connected || settings.failure.is_some() {
            return Vec::new();
        }
        let has_come = |at: Option<Timestamp>, after| match (later(at, after), now) {
            (Some(due), Some(now)) => due <= now,
            _ => false,
        };
        let mut requests = Vec::new();
        if settings.schema.is_none() && !settings.asked.schema {
            settings.asked.schema = true;
            requests.push(RequestBody::SettingsSchema);
        }
        let is_due = settings.is_text_due || has_come(settings.text_at, POLL);
        if is_due && !settings.asked.text {
            settings.asked.text = true;
            settings.is_text_due = false;
            requests.push(RequestBody::SettingsText);
        }
        let is_due = settings.harnesses.is_none() || has_come(settings.harnesses_due, 0);
        // It runs every Harness that is installed, so it is asked for only where it shows.
        if tab == SettingsTab::Profiles && is_due && !settings.asked.harnesses {
            settings.asked.harnesses = true;
            settings.harnesses_due = None;
            settings.built_for = None;
            requests.push(RequestBody::HarnessList);
        }
        requests.into_iter().map(Effect::Request).collect()
    }

    /// Takes Steady's answer to a request that the settings [made](is_request).
    pub(super) fn settings_answered(&mut self, body: RequestBody, outcome: Outcome) -> Vec<Effect> {
        let settings = &mut self.settings;
        match (body, outcome) {
            (
                RequestBody::SettingsSchema,
                Outcome::Result(ResponseBody::SettingsSchema { schema }),
            ) => {
                settings.asked.schema = false;
                settings.schema = Some(SteadysSchema::new(&schema));
            }
            (
                RequestBody::SettingsText,
                Outcome::Result(ResponseBody::SettingsText { revision, text }),
            ) => {
                settings.asked.text = false;
                settings.text_at = self.now;
                if settings.unreadable.take().is_some() {
                    settings.built_for = None;
                }
                let before = settings.steadys.as_ref();
                // Most of the time nothing has changed, and then nothing is drawn again.
                let is_same =
                    |it: &SteadysFile| !it.is_behind && it.revision == revision && it.text == text;
                let is_new = !before.is_some_and(is_same);
                if is_new {
                    let steadys = SteadysFile::new(revision, text, before);
                    let profiles = |it: &SteadysFile| it.own.as_ref()?.get("profiles").cloned();
                    // Which Harnesses there are, and in which version, only Steady can say.
                    if before.is_some_and(|before| profiles(before) != profiles(&steadys)) {
                        settings.harnesses_due = later(self.now, SETTLE);
                    }
                    settings.steadys = Some(steadys);
                    settings.built_for = None;
                }
                self.renew_base();
                return Vec::new();
            }
            (
                RequestBody::HarnessList,
                Outcome::Result(ResponseBody::HarnessList { harnesses }),
            ) => {
                settings.asked.harnesses = false;
                settings.harnesses = Some(harnesses);
            }
            (RequestBody::SettingsText, Outcome::Error(error))
                if error.code != ErrorCode::UnknownRequest =>
            {
                settings.asked.text = false;
                settings.text_at = self.now;
                self.text_unreadable(error.message);
                return Vec::new();
            }
            (RequestBody::SettingsSchema | RequestBody::SettingsText, Outcome::Error(error)) => {
                settings.asked.schema = false;
                settings.asked.text = false;
                settings.failure = Some(error.message);
            }
            (RequestBody::HarnessList, Outcome::Error(error)) => {
                settings.asked.harnesses = false;
                settings.harnesses.get_or_insert_default();
                self.fail(format!("The Harnesses can't be listed: {}", error.message));
            }
            (
                RequestBody::ProfileSignIn { profile },
                Outcome::Result(ResponseBody::ProfileSignInStarted { terminal_id }),
            ) => {
                settings.signing_in = Some(terminal_id.clone());
                let title = format!("Sign in: {profile}");
                return self.open_full_screen_terminal(terminal_id, title);
            }
            (
                body @ (RequestBody::SettingsEdit { .. } | RequestBody::SecretSet { .. }),
                outcome,
            ) => return self.edit_answered(&body, outcome),
            (_, Outcome::Error(error)) => self.fail(error.message),
            (_, Outcome::Result(_)) => {}
        }
        self.settings.built_for = None;
        Vec::new()
    }

    /// Says why Steady couldn't read its file, which it is asked for again later.
    fn text_unreadable(&mut self, why: String) {
        self.tell_conflicted_form(&why);
        let settings = &mut self.settings;
        if settings.unreadable.as_ref() == Some(&why) {
            return;
        }
        // The row that says so may not be on the screen.
        let has_rows = settings.steadys.is_some();
        settings.unreadable = Some(why.clone());
        settings.built_for = None;
        if has_rows && self.view == Some(View::Settings) {
            self.fail(why);
        }
    }

    /// Has the Harnesses asked for again once a sign-in is over.
    pub(super) fn full_screen_closed(&mut self, terminal: &TerminalId) {
        let settings = &mut self.settings;
        if settings.signing_in.take_if(|it| it == terminal).is_some() {
            settings.harnesses_due = later(self.now, SETTLE);
        }
        self.welcome_full_screen_closed(terminal);
    }

    pub(super) fn turn_settings(&mut self, at: usize) -> Option<Effect> {
        let tab = *SettingsTab::ALL.get(at)?;
        self.page_state = Default::default();
        Some(self.remember(Memory::TurnedSettings(tab)))
    }

    /// Turns to a tab with Steady's settings, unless one is open.
    pub(super) fn show_steadys_settings(&mut self) -> Option<Effect> {
        let is_open = self.view().settings_tab().is_steadys();
        (!is_open).then(|| self.turn_settings(0)).flatten()
    }

    /// Opens the settings of the conversation over it.
    pub(super) fn open_conversation_settings(&mut self) {
        if self.view().is_thread() {
            self.settings.over_conversation = None;
            self.settings.held_over_conversation = None;
            self.open_popup(Popup::ConversationSettings);
        }
    }

    /// What the selected row or group is about.
    fn selected_what(&self) -> Option<What> {
        let view = self.view();
        let (outline, selection) = if self.is_over_conversation() {
            (
                view.conversation_settings(),
                view.selected_over_conversation(),
            )
        } else if self.view == Some(View::Settings) {
            (view.settings_page(), self.page_state.selection.as_ref())
        } else {
            return None;
        };
        match outline.selected(selection)? {
            Target::Row(id) => self.settings.what(&id).cloned(),
            Target::Group(name) => self
                .settings
                .section(&name)?
                .profile
                .clone()
                .map(What::Profile),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RENAMED;

    #[test]
    fn the_renamed_keys_are_the_ones_that_steady_reads() {
        let registry = include_str!("../../../stead-daemon/src/settings.rs");
        let calls = registry.split(".renamed(").skip(1);
        let theirs = calls.map(|call| {
            let mut names = call.split('"').skip(1).step_by(2);
            [names.next().unwrap(), names.next().unwrap()]
        });
        let theirs: Vec<_> = theirs.collect();
        let ours = RENAMED.map(|(old, new)| [old.join("."), new.join(".")]);
        assert_eq!(theirs, ours);
    }
}
