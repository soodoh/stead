//! The rows of the Settings View: each setting with its value and where that comes from, and under
//! the selected one what every scope has.

use ratatui::style::Stylize;
use serde_json::{Value as Json, json};
use stead_protocol::harness::{HarnessBinary, HarnessInfo, HarnessProfileInfo};
use unicode_width::UnicodeWidthStr;

use super::schema::{self, Kind, Setting};
use super::write::{PRESET, PRESETS, Scope, preset_of};
use super::{Settings, SettingsTab, SteadysFile};
use crate::app::ViewState;
use crate::app::outline::{Group, Hint, Outline, Row, Target};
use crate::config::value::{dotted, lookup_json};
use crate::keymap::{Action, Context};
use crate::text::{one_line, truncate};

/// How wide a value gets beside its setting's name. The detail has all of it.
const VALUE_WIDTH: usize = 22;

/// What is said of a file that isn't TOML.
pub(super) const NOT_TOML: &str = "It isn't valid TOML, so what it says can't show here.";

/// What stands in for a credential.
const MASK: &str = "••••••";

/// The rows that fold together.
#[derive(Clone, Debug)]
pub(super) struct Section {
    name: String,
    title: String,
    /// Whether it comes folded.
    comes_folded: bool,
    /// The Harness profile that it is about.
    pub(super) profile: Option<Profile>,
    rows: Vec<(Row, What)>,
}

/// A Harness profile, as the View knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Profile {
    pub(super) slug: String,
    /// Whether it is in `steady.toml`.
    pub(super) is_configured: bool,
    pub(super) signs_in: bool,
}

/// What a row is about.
#[derive(Clone, Debug)]
pub(super) enum What {
    /// Something to read.
    Note,
    /// The preset picker of `[conversation]`.
    Preset,
    /// A setting, which is changed in this scope.
    Setting {
        scope: Scope,
        setting: Box<Setting>,
        /// What it is in the tab's scope, itself or from another one.
        value: Option<Json>,
        /// Whether the scope has it itself.
        is_own: bool,
    },
    /// Signing in to this profile's Harness.
    SignIn(Profile),
    /// A Harness profile, by its group's own line.
    Profile(Profile),
}

/// What the scopes have for a setting, the one that wins first.
struct Scopes<'a> {
    /// The open Project's, on the tab that changes the Environment's. The detail alone has it.
    project: Option<Option<&'a Json>>,
    all: Vec<(&'static str, Option<&'a Json>)>,
}

impl<'a> Scopes<'a> {
    /// The name and the value of the one that wins.
    fn winner(&self) -> Option<(&'static str, &'a Json)> {
        self.all
            .iter()
            .find_map(|(name, value)| Some((*name, (*value)?)))
    }
}

/// What a value shows as. A credential doesn't show, only where it is.
pub(super) fn shown(setting: &Setting, value: Option<&Json>) -> String {
    let Some(value) = value else {
        return "not set".to_owned();
    };
    match (setting.kind, value) {
        (Kind::Table, Json::Object(entries)) => {
            let is_entry = |name: &&String| !schema::has_property(&setting.schema, name);
            count(entries.keys().filter(is_entry).count())
        }
        (Kind::List, Json::Array(items)) => count(items.len()),
        (Kind::Entry, _) => String::new(),
        (Kind::Secret, value) => credential(value, setting.is_sensitive),
        (_, value) if setting.is_sensitive => credential(value, true),
        (_, value) => plain(value),
    }
}

fn count(entries: usize) -> String {
    match entries {
        0 => "none".to_owned(),
        1 => "1 entry".to_owned(),
        entries => format!("{entries} entries"),
    }
}

fn credential(value: &Json, is_sensitive: bool) -> String {
    if let Some(name) = value["secret"].as_str() {
        format!("{MASK} (secret {name})")
    } else if let Some(name) = value["env"].as_str() {
        format!("${name}")
    } else if is_sensitive {
        MASK.to_owned()
    } else {
        plain(value)
    }
}

fn plain(value: &Json) -> String {
    match value {
        Json::Null => "not set".to_owned(),
        Json::Bool(true) => "on".to_owned(),
        Json::Bool(false) => "off".to_owned(),
        Json::String(text) if text.is_empty() => "empty".to_owned(),
        Json::String(text) => text.clone(),
        Json::Number(number) => number.to_string(),
        Json::Array(items) if items.is_empty() => "none".to_owned(),
        Json::Array(items) => {
            let is_nested = items.iter().any(Json::is_array);
            let items: Vec<String> = items.iter().map(plain).collect();
            items.join(if is_nested { " | " } else { ", " })
        }
        Json::Object(entries) => {
            let entries = entries.iter().filter(|(_, value)| !is_nothing(value));
            let entries: Vec<String> = entries
                .map(|(name, value)| format!("{name} {}", plain(value)))
                .collect();
            entries.join(", ")
        }
    }
}

fn is_nothing(value: &Json) -> bool {
    value.is_null() || value.as_object().is_some_and(|it| it.is_empty())
}

/// The lines that say what each of `scopes` has, with a mark at the one that wins.
fn scope_lines(setting: &Setting, scopes: &Scopes<'_>) -> Vec<String> {
    let project = scopes.project.map(|value| ("Project", value));
    let all: Vec<_> = project
        .into_iter()
        .chain(scopes.all.iter().copied())
        .collect();
    let winner = all.iter().position(|(_, value)| value.is_some());
    let width = all.iter().map(|(name, _)| name.width()).max();
    let width = width.unwrap_or_default();
    let lines = all.iter().enumerate().map(|(at, (name, value))| {
        let mark = if Some(at) == winner { "●" } else { "○" };
        let value = one_line(&shown(setting, *value));
        // An entry has no value of its own.
        let value = match (setting.kind, value.as_str()) {
            (Kind::Entry | Kind::Item(_), "") => "there".to_owned(),
            (_, value) => value.to_owned(),
        };
        format!("{mark} {name:<width$}  {value}")
    });
    lines.collect()
}

/// The row of a setting called `title`, with what goes under its description.
fn setting_row(
    id: String,
    title: String,
    scope: Scope,
    setting: Setting,
    scopes: &Scopes<'_>,
    more: Vec<String>,
) -> (Row, What) {
    let winner = scopes.winner();
    let value = winner.map(|(_, value)| value.clone());
    let is_own = scopes.all.first().is_some_and(|(_, value)| value.is_some());
    let source = winner.map_or("default", |(name, _)| name);
    let text = match (&value, setting.kind) {
        // The detail has the names too.
        (Some(Json::Object(entries)), Kind::Value | Kind::Item(_)) => {
            let values = entries
                .values()
                .filter(|it| !it.is_object() && !it.is_null());
            values.map(plain).collect::<Vec<_>>().join(", ")
        }
        (Some(it), Kind::Secret) if it.get("secret").is_some() => MASK.to_owned(),
        _ => shown(&setting, value.as_ref()),
    };
    let text = truncate(&one_line(&text), VALUE_WIDTH);
    let right = match text.as_str() {
        "" => source.to_owned(),
        text => format!("{text} · {source}"),
    };
    let description = Some(setting.description()).filter(|it| !it.is_empty());
    let mut detail: Vec<String> = description.into_iter().collect();
    detail.extend(scope_lines(&setting, scopes));
    detail.extend(more);
    let row = Row {
        id,
        mark: if is_own { "●".green() } else { "".into() },
        title,
        right,
        detail,
        ..Row::default()
    };
    let what = What::Setting {
        scope,
        setting: Box::new(setting),
        value,
        is_own,
    };
    (row, what)
}

fn note(id: &str, title: String, detail: Vec<String>) -> (Row, What) {
    let row = Row {
        id: id.to_owned(),
        mark: "◆".red(),
        title,
        detail,
        ..Row::default()
    };
    (row, What::Note)
}

/// The rows of `settings`, in the groups of their outermost tables. The ones outside any table come
/// first.
fn grouped(
    tab: SettingsTab,
    settings: Vec<Setting>,
    row: impl Fn(String, String, Setting) -> (Row, What),
) -> Vec<Section> {
    let mut sections: Vec<Section> = Vec::new();
    for setting in settings {
        let name = setting.name();
        // One that isn't in a table is alone at the top of the file.
        let is_alone = setting.path.len() == 1 && setting.kind == Kind::Value;
        let table = match is_alone {
            true => String::new(),
            false => setting.path[0].clone(),
        };
        let title = match name
            .strip_prefix(&table)
            .and_then(|it| it.strip_prefix('.'))
        {
            Some(title) if !is_alone => title.to_owned(),
            _ => name.clone(),
        };
        let group = format!("settings.{}.{table}", tab.name());
        let row = row(name, title, setting);
        match sections.iter_mut().find(|it| it.name == group) {
            Some(section) => section.rows.push(row),
            None => {
                let section = Section {
                    name: group,
                    title: if is_alone {
                        "general".to_owned()
                    } else {
                        table
                    },
                    comes_folded: false,
                    profile: None,
                    rows: vec![row],
                };
                let at = if is_alone { 0 } else { sections.len() };
                sections.insert(at, section);
            }
        }
    }
    sections
}

/// Says that `file` is refused, over the settings.
fn refused(tab: SettingsTab, file: &str, error: &str, is_toml: bool) -> Section {
    let detail = [
        "The settings from before stay in force until it is mended.",
        match is_toml {
            // What is wrong can be mended here, so it has to show.
            true => "What shows here is what the file says, as far as it can be read.",
            false => NOT_TOML,
        },
    ];
    trouble(tab, "refused", format!("{file} is refused"), error, &detail)
}

/// Says over the settings what is wrong.
fn trouble(tab: SettingsTab, id: &str, title: String, error: &str, detail: &[&str]) -> Section {
    let detail = detail.iter().map(|&line| line.to_owned()).collect();
    Section {
        name: format!("settings.{}.{id}", tab.name()),
        title,
        comes_folded: false,
        profile: None,
        rows: vec![note(id, one_line(error), detail)],
    }
}

impl Settings {
    /// What the row with this id is about.
    pub(super) fn what(&self, id: &str) -> Option<&What> {
        let mut rows = self.sections.iter().flat_map(|section| &section.rows);
        rows.find(|(row, _)| row.id == id).map(|(_, what)| what)
    }

    pub(super) fn section(&self, name: &str) -> Option<&Section> {
        self.sections.iter().find(|section| section.name == name)
    }
}

/// The name of a profile's group.
pub(super) fn profile_group(slug: &str) -> String {
    format!("settings.profiles.{slug}")
}

impl ViewState<'_> {
    /// The groups of the settings that show.
    pub(super) fn setting_groups(&self) -> Vec<Group> {
        let sections = self.settings.sections.iter().map(|section| Group {
            name: section.name.clone(),
            title: section.title.clone(),
            folded: self.is_folded(&section.name, section.comes_folded),
            rows: section.rows.iter().map(|(row, _)| row.clone()).collect(),
        });
        sections.collect()
    }

    /// The keys that act on the selected group.
    pub(super) fn section_hints(&self, page: &Outline, selection: Option<&Target>) -> Vec<Hint> {
        let hint = |action, label| self.hint(Context::Settings, action, label);
        let mut hints: Vec<Hint> = hint(Action::Fold, "fold or unfold").into_iter().collect();
        if let Some(Target::Group(name)) = page.selected(selection)
            && let Some(profile) = self
                .settings
                .section(&name)
                .and_then(|it| it.profile.as_ref())
        {
            hints.extend(self.profile_hints(profile));
        }
        hints
    }

    fn profile_hints(&self, profile: &Profile) -> Vec<Hint> {
        let hint = |action, label| self.hint(Context::Settings, action, label);
        let own = |hint: Option<Hint>| hint.filter(|_| profile.is_configured);
        let hints = [
            hint(Action::SignIn, "sign in").filter(|_| profile.signs_in),
            own(hint(Action::RenameProfile, "rename")),
            own(hint(Action::ClearSetting, "remove")),
        ];
        hints.into_iter().flatten().collect()
    }

    /// Gives the selected row the keys that act on it.
    pub(super) fn hint_at_setting(
        &self,
        page: &mut Outline,
        selection: Option<&Target>,
        context: Context,
    ) {
        let Some(id) = page.selected_row(selection).map(|row| row.id.clone()) else {
            return;
        };
        let open = |label| self.hint(context, Action::Open, label);
        let hint = |action, label| self.hint(Context::Settings, action, label);
        let mut hints: Vec<Option<Hint>> = Vec::new();
        match self.settings.what(&id) {
            Some(What::Preset) => hints.push(open("choose")),
            Some(What::SignIn(_)) => hints.push(open("sign in")),
            Some(What::Setting {
                scope,
                setting,
                value,
                is_own,
            }) => {
                hints.push(match setting.kind {
                    Kind::Value if setting.is_boolean() && value.is_some() => {
                        open("turn on or off")
                    }
                    Kind::Value | Kind::Secret | Kind::Item(_) => open("edit"),
                    Kind::Table | Kind::List => open("add an entry"),
                    Kind::Entry => open("set it up").filter(|_| value.is_none()),
                });
                let can_override = setting.is_overridable
                    && *scope == Scope::Environment
                    && self.project_path().is_some();
                hints.push(hint(Action::OverrideSetting, "override").filter(|_| can_override));
                let clear = match setting.kind {
                    Kind::Entry | Kind::Item(_) => "remove",
                    _ => "clear",
                };
                hints.push(hint(Action::ClearSetting, clear).filter(|_| *is_own));
            }
            Some(What::Note | What::Profile(_)) | None => {}
        }
        let rows = page.groups.iter_mut().flat_map(|group| &mut group.rows);
        if let Some(row) = rows.into_iter().find(|row| row.id == id) {
            row.hints = hints.into_iter().flatten().collect();
        }
    }

    /// The settings of `tab`, from what is known now.
    pub(super) fn build_sections(&self, tab: SettingsTab) -> Vec<Section> {
        if !tab.is_steadys() {
            return self.device_sections(tab);
        }
        let settings = self.settings;
        let (Some(schema), Some(file)) = (&settings.schema, &settings.steadys) else {
            return Vec::new();
        };
        let mut sections = match (tab, &file.own) {
            (SettingsTab::Profiles, _) => self.profile_sections(&schema.profile, file),
            // Every setting would look like nobody had set it.
            (_, None) => Vec::new(),
            (SettingsTab::Project, Some(own)) => self.project_sections(&schema.project, file, own),
            (_, Some(own)) => self.environment_sections(&schema.environment, file, own),
        };
        if let Some(refusal) = &settings.refusal {
            sections.insert(0, refused(tab, "steady.toml", refusal, file.is_toml));
        }
        if let Some(why) = settings.failure.as_ref().or(settings.unreadable.as_ref()) {
            let title = "steady.toml can't be read".to_owned();
            let detail: &[&str] = match file.own {
                Some(_) => &["What shows here is from before."],
                None => &[],
            };
            sections.insert(0, trouble(tab, "unreadable", title, why, detail));
        }
        sections
    }

    fn device_sections(&self, tab: SettingsTab) -> Vec<Section> {
        let settings = self.settings;
        let device = &settings.device;
        let mut all = schema::settings(&settings.device_schema, Some(&device.all));
        all.retain(|setting| tab.has(&setting.path[0]));
        let mut sections = grouped(tab, all, |id, title, setting| {
            let own = lookup_json(&device.own, &setting.path);
            let default = lookup_json(&settings.device_default, &setting.path);
            let default = default.filter(|it| !it.is_null());
            let (own, default) = match setting.kind {
                Kind::Item(at) => (
                    own.and_then(|it| it.get(at)),
                    default.and_then(|it| it.get(at)),
                ),
                // Its entries go over the ones that `stead` comes with.
                Kind::Table | Kind::Entry if own.is_some() => {
                    (lookup_json(&device.all, &setting.path), default)
                }
                _ => (own, default),
            };
            let scopes = Scopes {
                project: None,
                all: vec![("config.toml", own), ("default", default)],
            };
            setting_row(id, title, Scope::Device, setting, &scopes, Vec::new())
        });
        if tab == SettingsTab::Conversation
            && let Some(section) = sections.first_mut()
        {
            section.rows.insert(0, self.preset_row());
        }
        if let Some(error) = self.config_error {
            sections.insert(0, refused(tab, "config.toml", error, device.is_toml));
        }
        sections
    }

    fn preset_row(&self) -> (Row, What) {
        let preset = preset_of(&self.settings.device.all);
        let names: Vec<&str> = PRESETS.iter().map(|(name, ..)| *name).collect();
        let row = Row {
            id: "preset".to_owned(),
            title: "preset".to_owned(),
            right: preset.unwrap_or("custom").to_owned(),
            detail: vec![
                PRESET.to_owned(),
                format!("One of {}. Any other mix is custom.", names.join(", ")),
            ],
            ..Row::default()
        };
        (row, What::Preset)
    }

    fn environment_sections(&self, schema: &Json, file: &SteadysFile, own: &Json) -> Vec<Section> {
        let path = self.project_path();
        let project = path.as_deref().and_then(|path| file.project(path));
        let all = schema::settings(schema, Some(own));
        grouped(SettingsTab::Environment, all, |id, title, setting| {
            let own = in_table(own, &setting);
            let default = setting.default.clone();
            let can_differ = path.is_some() && setting.is_overridable;
            let scopes = Scopes {
                project: can_differ.then(|| project.and_then(|it| in_table(it, &setting))),
                all: vec![("Environment", own), ("default", default.as_ref())],
            };
            setting_row(id, title, Scope::Environment, setting, &scopes, Vec::new())
        })
    }

    fn project_sections(
        &self,
        schema: &Json,
        file: &SteadysFile,
        environment: &Json,
    ) -> Vec<Section> {
        let Some(path) = self.project_path() else {
            return Vec::new();
        };
        let schemas = self.settings.schema.as_ref();
        let defaults = schemas.map(|it| schema::settings(&it.environment, None));
        let project = file.project(&path);
        let all = schema::settings(schema, project);
        grouped(SettingsTab::Project, all, |id, title, mut setting| {
            let own = project.and_then(|it| in_table(it, &setting));
            // Only the Environment's own schema says what the default is.
            let default = defaults.iter().flatten().find(|it| it.path == setting.path);
            let default = default.and_then(|it| it.default.clone());
            setting.default = default.clone();
            let mut all = vec![("Project", own)];
            if setting.is_overridable {
                all.push(("Environment", in_table(environment, &setting)));
            }
            all.push(("default", default.as_ref()));
            let scope = Scope::Project(path.clone());
            let scopes = Scopes { project: None, all };
            setting_row(id, title, scope, setting, &scopes, Vec::new())
        })
    }

    fn profile_sections(&self, schema: &Json, file: &SteadysFile) -> Vec<Section> {
        let harnesses = self.settings.harnesses.iter().flatten();
        let listed = harnesses.flat_map(|harness| {
            let profiles = harness.profiles.iter();
            profiles.map(move |profile| (profile.slug.as_str(), Some((harness, profile))))
        });
        // Those that no Harness has are in the file alone. It also knows first of a new one, and of
        // one that is gone, unless it isn't TOML: then only Steady knows.
        let mut all: Vec<_> = listed
            .filter(|(slug, it)| {
                let is_gone = |(_, info): &(_, &HarnessProfileInfo)| {
                    let is_there = file.profiles().any(|(name, _)| name == slug);
                    file.is_toml && info.configured && !is_there
                };
                !it.as_ref().is_some_and(is_gone)
            })
            .collect();
        for (slug, _) in file.profiles() {
            if !all.iter().any(|(it, _)| it == slug) {
                all.push((slug, None));
            }
        }
        let sections = all.into_iter();
        sections
            .map(|(slug, info)| self.profile_section(schema, file, slug, info))
            .collect()
    }

    fn profile_section(
        &self,
        schema: &Json,
        file: &SteadysFile,
        slug: &str,
        info: Option<(&HarnessInfo, &HarnessProfileInfo)>,
    ) -> Section {
        let own = file.profiles().find(|(name, _)| *name == slug);
        let own = own.map(|(_, it)| it);
        let info_has = |has: fn(&HarnessProfileInfo) -> bool| info.map(|(_, it)| has(it));
        // Steady has it from a version of the file that wasn't read here.
        let is_only_listed = own.is_none() && info_has(|it| it.configured) == Some(true);
        let harness = own.and_then(|it| it["harness"].as_str()).unwrap_or(slug);
        // Steady hasn't listed a profile yet that was only just added.
        let mut harnesses = self.settings.harnesses.iter().flatten();
        let listed = info.map(|(harness, _)| harness);
        let known = listed.or_else(|| harnesses.find(|it| it.id == harness));
        let profile = Profile {
            slug: slug.to_owned(),
            is_configured: own.is_some() || is_only_listed,
            signs_in: known.is_some_and(|it| it.signs_in),
        };
        let is_enabled = match own {
            Some(own) => own.get("enabled") != Some(&json!(false)),
            None => info_has(|it| it.enabled) != Some(false),
        };
        let is_listing = self.settings.asked.harnesses || self.settings.harnesses_due.is_some();
        let (binary, detail) = match (info, known) {
            (Some((harness, profile)), _) => {
                let (version, detail) = version(harness, &profile.binary);
                (format!("{}{version}", harness.name), detail)
            }
            (None, Some(harness)) if is_listing => {
                (format!("{}, checking…", harness.name), Vec::new())
            }
            (None, Some(harness)) => (format!("{}, version unknown", harness.name), Vec::new()),
            // Once Steady has listed the Harnesses, one that isn't among them is none.
            (None, None) if self.settings.harnesses.is_none() => {
                (format!("{harness}, checking…"), Vec::new())
            }
            (None, None) => (format!("Stead knows no Harness {harness}"), Vec::new()),
        };
        let off = if is_enabled { "" } else { " · off" };
        let id = |name: &str| format!("{}#{name}", dotted(&[slug.to_owned()]));
        let mut rows = Vec::new();
        let mut binary_row = Row {
            id: id("binary"),
            title: binary.clone(),
            detail,
            ..Row::default()
        };
        if !profile.is_configured {
            let comes = "Stead comes with this profile. A change puts it in steady.toml.";
            binary_row.detail.push(comes.to_owned());
        }
        let is_known = file.own.is_some() && !is_only_listed;
        if !is_known {
            let detail = "Its settings show once steady.toml is mended.";
            binary_row.detail.push(detail.to_owned());
        }
        rows.push((binary_row, What::Note));
        if profile.signs_in {
            let row = Row {
                id: id("sign_in"),
                title: "Sign in…".to_owned(),
                detail: vec!["Opens the Harness's own TUI over the screen.".to_owned()],
                ..Row::default()
            };
            rows.push((row, What::SignIn(profile.clone())));
        }
        let instructions = info.and_then(|(_, it)| it.instructions.as_deref());
        let settings = is_known.then(|| schema::settings(schema, own));
        for setting in settings.into_iter().flatten() {
            let name = setting.name();
            let value = own.and_then(|it| in_table(it, &setting));
            let default = setting.default.clone();
            let scopes = Scopes {
                project: None,
                all: vec![("Environment", value), ("default", default.as_ref())],
            };
            let is_on = scopes.winner().is_none_or(|(_, it)| *it != json!(false));
            let more = match setting.path.iter().map(String::as_str).collect::<Vec<_>>()[..] {
                ["instructions", "stead"] => instructions_lines(is_on, instructions, is_listing),
                _ => Vec::new(),
            };
            let scope = Scope::Profile(slug.to_owned());
            rows.push(setting_row(id(&name), name, scope, setting, &scopes, more));
        }
        Section {
            name: profile_group(slug),
            title: format!("{slug} · {binary}{off}"),
            comes_folded: true,
            profile: Some(profile),
            rows,
        }
    }
}

/// What `table` has for `setting`.
fn in_table<'a>(table: &'a Json, setting: &Setting) -> Option<&'a Json> {
    let value = lookup_json(table, &setting.path)?;
    match setting.kind {
        Kind::Item(at) => value.get(at),
        _ => Some(value),
    }
}

/// Which version of `harness` is there, for behind its name, and what more there is to say.
fn version(harness: &HarnessInfo, binary: &HarnessBinary) -> (String, Vec<String>) {
    match binary {
        HarnessBinary::Found {
            path,
            version,
            tested,
        } => {
            let shown = match version {
                Some(version) => format!(" {version}"),
                None => ", version unknown".to_owned(),
            };
            let tested = match (tested, &harness.tested_versions) {
                (true, _) => Some("Stead is tested with this version.".to_owned()),
                (false, Some(versions)) => Some(format!("Stead is tested with {versions}.")),
                (false, None) => None,
            };
            (
                shown,
                [Some(path.clone()), tested].into_iter().flatten().collect(),
            )
        }
        HarnessBinary::Missing { looked_for } => {
            let detail = looked_for.iter().map(|it| format!("There is no {it}."));
            (", not found".to_owned(), detail.collect())
        }
    }
}

/// What Stead adds to a Harness's prompt, for beside the setting that turns it on or off.
fn instructions_lines(is_on: bool, text: Option<&str>, is_listing: bool) -> Vec<String> {
    match text.filter(|_| is_on) {
        Some(text) => {
            let lines = text.lines().map(str::to_owned);
            ["".to_owned(), "Stead sends:".to_owned()]
                .into_iter()
                .chain(lines)
                .collect()
        }
        None if is_on && is_listing => vec!["Asking Steady what it sends…".to_owned()],
        None if is_on => vec!["Steady doesn't say what it sends.".to_owned()],
        None => vec!["Nothing is sent.".to_owned()],
    }
}
