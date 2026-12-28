//! Changes the settings, each for the version of the file that the user saw. When the file has
//! changed since, nothing is written: the View shows what it says now, and an open form keeps what
//! is in it.

use serde_json::{Value as Json, json};
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, ResponseBody};
use stead_protocol::settings::{SecretText, SettingsEdit, SettingsRevision, SettingsScope};

use super::form::{Answer, Cell, Field, Form, fields_of};
use super::rows::{Profile, What, profile_group, shown};
use super::schema::{self, Kind, Setting};
use super::{SETTLE, Settings, SettingsTab, later};
use crate::app::outline::{Move, Outcome as PageOutcome, Part, Target};
use crate::app::{App, Effect, Memory, Popup};
use crate::config::value::{self, dotted, lookup_json};
use crate::config::{Edit, EditError, Revision, View};
use crate::text::one_line;

/// The settings of `[conversation]` that a preset covers.
const COVERED: [&str; 6] = [
    "thinking",
    "tools",
    "output",
    "subagents",
    "messages",
    "finished",
];

/// What choosing a preset does, for people.
pub(super) const PRESET: &str =
    "Sets thinking, tools, output, subagents, messages and finished at once.";

/// The presets of `[conversation]`: the name of each, what it is for, and the values of
/// [`COVERED`].
pub(super) const PRESETS: [(&str, &str, [&str; 6]); 4] = [
    (
        "default",
        "How Stead comes.",
        ["collapse", "group", "inline", "rows", "show", "fold"],
    ),
    (
        "panel",
        "Output has a box above the composer.",
        ["collapse", "group", "panel", "rows", "show", "fold"],
    ),
    (
        "full",
        "Everything shows, and nothing folds.",
        ["show", "list", "inline", "rows", "show", "open"],
    ),
    (
        "zen",
        "Only the final replies.",
        ["hide", "hide", "hide", "hide", "hide", "fold"],
    ),
];

/// What the user is told who changes something before the last change has been answered.
const UNANSWERED: &str = "Steady hasn't answered the last change yet";

/// What the user is told who saves something before the text of the last change has come.
const BEHIND: &str = "Reading steady.toml after the last change. Try again";

/// The preset that `settings` come to, if they do.
pub(super) fn preset_of(settings: &Json) -> Option<&'static str> {
    let conversation = &settings["conversation"];
    let is_it = |values: &[&str; 6]| {
        let mut settings = COVERED.iter().zip(values);
        settings.all(|(name, value)| conversation[*name] == *value)
    };
    let preset = PRESETS.iter().find(|(_, _, values)| is_it(values));
    preset.map(|(name, ..)| *name)
}

/// Where a setting is changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) enum Scope {
    /// This Device's `config.toml`.
    Device,
    /// `steady.toml`.
    Environment,
    /// The part of it for the Project with its repository here.
    Project(String),
    /// The part of it for this Harness profile.
    Profile(String),
}

impl Scope {
    fn file(&self) -> &'static str {
        match self {
            Self::Device => "config.toml",
            _ => "steady.toml",
        }
    }

    /// The scope as Steady knows it.
    fn steadys(&self) -> SettingsScope {
        match self {
            Self::Project(path) => SettingsScope::Project {
                repo_path: path.clone(),
            },
            Self::Profile(slug) => SettingsScope::Profile { slug: slug.clone() },
            Self::Device | Self::Environment => SettingsScope::Environment,
        }
    }
}

/// The version of the file that an edit is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) enum Base {
    Device(Revision),
    Steady(SettingsRevision),
}

/// What saving a form does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) enum Purpose {
    /// Sets this setting, whose value is the form's one field, or a table of its fields.
    Set(Scope, Box<Setting>),
    /// Adds an entry to this table, under the name in the first field.
    AddEntry(Scope, Box<Setting>),
    /// Puts a table in this list, in place of the one that it was opened for.
    PutItem(Scope, Box<Setting>, Option<Json>),
    /// Sets what a preset covers.
    Preset,
    AddProfile,
    RenameProfile(String),
    RemoveProfile(String),
}

/// An edit that hasn't been answered.
#[derive(Clone, Debug)]
pub(super) struct Writing {
    /// The form that waits for it. The user may have left it since, and opened another.
    form: Option<u64>,
    /// Where it changes something.
    scope: Scope,
    /// The request that goes after the one that was sent.
    then: Option<RequestBody>,
    /// What to say once it is written.
    note: Option<String>,
    /// The Harness profile to go to then.
    profile: Option<String>,
}

/// A change to a setting in one scope.
enum Change {
    Set(Vec<String>, Json),
    Clear(Vec<String>),
}

/// What an edit is, before it is known how to send it.
#[derive(Default)]
struct Plan {
    changes: Vec<Change>,
    /// Edits to the Harness profiles themselves, which go before the changes.
    profiles: Vec<SettingsEdit>,
    /// A secret to store first, by its name.
    secret: Option<(String, String)>,
    note: Option<String>,
    profile: Option<String>,
}

impl Plan {
    fn set(path: Vec<String>, value: Json) -> Self {
        Self {
            changes: vec![Change::Set(path, value)],
            ..Self::default()
        }
    }

    fn clear(paths: Vec<Vec<String>>) -> Self {
        Self {
            changes: paths.into_iter().map(Change::Clear).collect(),
            ..Self::default()
        }
    }
}

/// The names of the secrets that `value` refers to, each as often as it does.
fn secrets_in(value: &Json, names: &mut Vec<String>) {
    match value {
        Json::Object(entries) => match (entries.len(), entries.get("secret")) {
            (1, Some(Json::String(name))) => names.push(name.clone()),
            _ => entries.values().for_each(|it| secrets_in(it, names)),
        },
        Json::Array(items) => items.iter().for_each(|it| secrets_in(it, names)),
        _ => {}
    }
}

/// `path` with `name` at its end.
fn under(path: &[String], name: &str) -> Vec<String> {
    path.iter().cloned().chain([name.to_owned()]).collect()
}

/// `old` with the answers to `fields`. What it has besides stays.
fn table_of(fields: &[Field], answers: Vec<Option<Answer>>, old: Option<&Json>) -> Json {
    let mut table = old.and_then(Json::as_object).cloned().unwrap_or_default();
    for (field, answer) in fields.iter().zip(answers) {
        match answer {
            Some(Answer::Value(value)) => {
                table.insert(field.name.clone(), value);
            }
            Some(Answer::Secret(_)) | None => {
                table.shift_remove(&field.name);
            }
        }
    }
    Json::Object(table)
}

impl Settings {
    /// The version of the file with the settings of `scope`, if it has been read.
    fn base(&self, scope: &Scope) -> Option<Base> {
        match scope {
            Scope::Device => Some(Base::Device(self.device.revision)),
            _ => Some(Base::Steady(self.steadys.as_ref()?.revision.clone())),
        }
    }

    /// What the file has itself for `scope`.
    fn own(&self, scope: &Scope) -> Option<&Json> {
        let steadys = self.steadys.as_ref();
        match scope {
            Scope::Device => Some(&self.device.own),
            Scope::Environment => steadys?.own.as_ref(),
            Scope::Project(path) => steadys?.project(path),
            Scope::Profile(slug) => steadys?.own.as_ref()?.get("profiles")?.get(slug),
        }
    }

    /// Whether the version of the file that an edit in `scope` is for is TOML. If it isn't, what
    /// [`own`](Self::own) gives is from the one before.
    fn is_toml(&self, scope: &Scope) -> bool {
        match scope {
            Scope::Device => self.device.is_toml,
            _ => self.steadys.as_ref().is_some_and(|it| it.is_toml),
        }
    }

    /// Whether what the file has for `scope` is still being asked for after an edit. Until then, a
    /// list or a table can't be built again from it without losing that edit.
    fn is_behind(&self, scope: &Scope) -> bool {
        *scope != Scope::Device && self.steadys.as_ref().is_some_and(|it| it.is_behind)
    }

    /// Whether the file refers to the secret with this name.
    fn names_secret(&self, name: &str) -> bool {
        let mut names = Vec::new();
        if let Some(own) = self.own(&Scope::Environment) {
            secrets_in(own, &mut names);
        }
        names.iter().any(|it| it == name)
    }

    /// The items of a list now, as far as the file or else the default has any.
    fn items(&self, scope: &Scope, setting: &Setting) -> Vec<Json> {
        let own = self
            .own(scope)
            .and_then(|it| lookup_json(it, &setting.path));
        let items = own.or(setting.default.as_ref()).and_then(Json::as_array);
        items.cloned().unwrap_or_default()
    }

    /// The name to store the secret of a setting under: the one it has already, unless another
    /// setting has that too, or else one made from its own name.
    fn secret_name(&self, scope: &Scope, path: &[String]) -> String {
        let now = self.own(scope).and_then(|it| lookup_json(it, path));
        let now = now.and_then(|it| it["secret"].as_str());
        let mut names = Vec::new();
        if let Some(own) = self.own(&Scope::Environment) {
            secrets_in(own, &mut names);
        }
        let uses = |name: &str| names.iter().filter(|it| *it == name).count();
        if let Some(name) = now.filter(|name| uses(name) == 1) {
            return name.to_owned();
        }
        let outer = match scope {
            Scope::Profile(slug) => vec!["profiles", slug],
            Scope::Project(path) => vec!["projects", path],
            Scope::Device | Scope::Environment => Vec::new(),
        };
        let all: Vec<&str> = outer
            .into_iter()
            .chain(path.iter().map(String::as_str))
            .collect();
        let name = all.join(".");
        (1..)
            .map(|number| match number {
                1 => name.clone(),
                number => format!("{name}-{number}"),
            })
            .find(|name| uses(name) == 0)
            .expect("there is always another number")
    }
}

/// The form that a setting is edited in, but for its title, whose value is `value` now. A boolean
/// has one too, for when it is set in another scope.
fn fields_for(setting: &Setting, value: Option<&Json>) -> Vec<Field> {
    let schema = &setting.schema;
    if setting.kind == Kind::Secret {
        return vec![Field::secret(schema, value, setting.is_sensitive)];
    }
    if let Some(table) = schema::long_form(schema) {
        // The short form is the first of its settings.
        let first = schema::properties(table).next().map(|(name, _)| name);
        let long = match (value, first) {
            (Some(short @ Json::String(_)), Some(name)) => Some(json!({ name: short })),
            _ => value.cloned(),
        };
        return fields_of(table, long.as_ref());
    }
    match schema::table(schema).filter(|it| schema::entry(it).is_none()) {
        Some(table) => fields_of(table, value),
        None => vec![Field::new("", schema, value, false)],
    }
}

impl App {
    /// Opens what the row with this id leads to: a form, a sign-in, or nothing more than the other
    /// state of what is on or off.
    pub(in crate::app) fn open_setting(&mut self, id: &str) -> Vec<Effect> {
        match self.settings.what(id).cloned() {
            Some(What::Preset) => self.open_presets(),
            Some(What::SignIn(profile)) => return self.sign_in_to(&profile),
            Some(What::Setting {
                scope,
                setting,
                value,
                ..
            }) => {
                // One whose default depends on the machine has no other state to go to.
                let is_on = value.as_ref().and_then(Json::as_bool);
                if let Some(is_on) = is_on.filter(|_| setting.is_boolean()) {
                    let plan = Plan::set(setting.path.clone(), (!is_on).into());
                    return self.write_now(&scope, plan);
                }
                self.edit_setting(scope, *setting, value);
            }
            Some(What::Note | What::Profile(_)) | None => {}
        }
        Vec::new()
    }

    fn edit_setting(&mut self, scope: Scope, setting: Setting, value: Option<Json>) {
        let name = setting.name();
        let (title, fields, purpose, help) = match setting.kind {
            // What it has is edited on its own.
            Kind::Entry if value.is_some() => return,
            Kind::Table => {
                let schema = schema::entry(&setting.schema).cloned().unwrap_or_default();
                let mut fields = vec![Field::name("name", "What it is called.", "")];
                if schema::is_secret(&schema) {
                    let mut value = Field::secret(&schema, None, setting.is_sensitive);
                    value.name = "value".to_owned();
                    fields.push(value);
                } else if let Some(table) = schema::table(&schema) {
                    fields.extend(fields_of(table, None));
                } else {
                    fields.push(Field::new("value", &schema, None, false));
                }
                let help = setting.description();
                let title = format!("Add to {name}");
                (
                    title,
                    fields,
                    Purpose::AddEntry(scope.clone(), Box::new(setting)),
                    help,
                )
            }
            Kind::List | Kind::Item(_) => {
                let (is_new, item) = match setting.kind {
                    Kind::List => (true, setting.schema["items"].clone()),
                    _ => (false, setting.schema.clone()),
                };
                let table = schema::table(&item).cloned().unwrap_or_default();
                let old = value.filter(|_| !is_new);
                let fields = fields_of(&table, old.as_ref());
                let help = schema::description(&item);
                let title = if is_new {
                    format!("Add to {name}")
                } else {
                    name
                };
                (
                    title,
                    fields,
                    Purpose::PutItem(scope.clone(), Box::new(setting), old),
                    help,
                )
            }
            Kind::Value | Kind::Secret | Kind::Entry => {
                let fields = fields_for(&setting, value.as_ref());
                let help = match &fields[..] {
                    // It also says what a list takes.
                    [field] if !field.description.is_empty() => field.description.clone(),
                    _ => setting.description(),
                };
                (
                    name,
                    fields,
                    Purpose::Set(scope.clone(), Box::new(setting)),
                    help,
                )
            }
        };
        let title = match &scope {
            Scope::Project(_) => format!(
                "{title} for {}",
                self.view().project_name().unwrap_or_default()
            ),
            Scope::Profile(slug) => format!("{slug}: {title}"),
            Scope::Device | Scope::Environment => title,
        };
        self.open_form(&scope, title, fields, purpose, help);
    }

    fn open_form(
        &mut self,
        scope: &Scope,
        title: String,
        fields: Vec<Field>,
        purpose: Purpose,
        help: String,
    ) {
        let Some(base) = self.settings.base(scope) else {
            return;
        };
        let mut form = Form::new(title, fields, purpose, base);
        form.help = help;
        self.settings.forms += 1;
        form.id = self.settings.forms;
        form.is_over_conversation = matches!(self.popup, Some(Popup::ConversationSettings));
        self.open_popup(Popup::Form(Box::new(form)));
    }

    fn open_presets(&mut self) {
        let choices: Vec<Json> = PRESETS
            .iter()
            .map(|(name, what, _)| json!({ "const": name, "description": what }))
            .collect();
        let preset = preset_of(&self.settings.device.all);
        let preset = preset.map(Json::from);
        let field = Field::new("", &json!({ "oneOf": choices }), preset.as_ref(), false);
        let title = "Preset".to_owned();
        let help = PRESET.to_owned();
        self.open_form(&Scope::Device, title, vec![field], Purpose::Preset, help);
    }

    /// Sets the selected setting for the open Project alone.
    pub(in crate::app) fn override_setting(&mut self) {
        let Some(What::Setting {
            scope,
            setting,
            value,
            ..
        }) = self.selected_what()
        else {
            return;
        };
        match scope {
            Scope::Project(_) => self.edit_setting(scope, *setting, value),
            Scope::Environment if !setting.is_overridable => {
                self.inform(format!("{} is the same for every Project", setting.name()));
            }
            Scope::Environment => match self.view().project_path() {
                Some(path) => {
                    let scope = Scope::Project(path);
                    let own = self.settings.own(&scope);
                    let own = own.and_then(|it| lookup_json(it, &setting.path)).cloned();
                    self.edit_setting(scope, *setting, own.or(value));
                }
                None => self.inform("Open a Project to set it for that alone".to_owned()),
            },
            Scope::Device | Scope::Profile(_) => {
                self.inform("A Project can't have its own of this".to_owned());
            }
        }
    }

    /// Takes what is selected out of the file: a value, an entry, or a Harness profile.
    pub(in crate::app) fn clear_setting(&mut self) -> Vec<Effect> {
        let (scope, setting, is_own) = match self.selected_what() {
            Some(What::Setting {
                scope,
                setting,
                is_own,
                ..
            }) => (scope, setting, is_own),
            Some(What::Profile(profile)) => {
                self.ask_to_remove(&profile);
                return Vec::new();
            }
            _ => return Vec::new(),
        };
        if self.settings.is_behind(&scope) {
            self.inform(BEHIND.to_owned());
            return Vec::new();
        }
        let name = setting.name();
        let own = self.settings.own(&scope);
        let own = own.and_then(|it| lookup_json(it, &setting.path)).cloned();
        let Some(own) = own.filter(|_| is_own) else {
            self.inform(format!("{name} isn't set here"));
            return Vec::new();
        };
        let mut plan = match setting.kind {
            Kind::Item(at) => {
                let mut items = own.as_array().cloned().unwrap_or_default();
                if at < items.len() {
                    items.remove(at);
                }
                match items.is_empty() {
                    true => Plan::clear(vec![setting.path.clone()]),
                    false => Plan::set(setting.path.clone(), items.into()),
                }
            }
            Kind::Table => {
                // It can have tables of its own beside its entries, which stay.
                if schema::properties(&setting.schema).next().is_none() {
                    Plan::clear(vec![setting.path.clone()])
                } else {
                    let entries = own.as_object().into_iter().flatten();
                    let entries = entries
                        .map(|(name, _)| name)
                        .filter(|name| !schema::has_property(&setting.schema, name));
                    Plan::clear(entries.map(|name| under(&setting.path, name)).collect())
                }
            }
            Kind::Value | Kind::Secret | Kind::Entry | Kind::List => {
                Plan::clear(vec![setting.path.clone()])
            }
        };
        let mut secrets = Vec::new();
        secrets_in(&own, &mut secrets);
        plan.note = secrets.first().map(|name| {
            format!("The secret stays in the store; `stead secret rm {name}` removes it")
        });
        self.write_now(&scope, plan)
    }

    /// The Harness profile that is selected, by its own line or one of its settings.
    fn selected_profile(&self) -> Option<Profile> {
        let page = self.outline()?;
        let group = match page.selected(self.page_state.selection.as_ref())? {
            Target::Group(name) => name,
            Target::Row(id) => {
                let mut groups = page.groups.iter();
                let group = groups.find(|group| group.rows.iter().any(|row| row.id == id));
                group?.name.clone()
            }
        };
        self.settings.section(&group)?.profile.clone()
    }

    /// Opens the form for a new Harness profile.
    pub(in crate::app) fn add_profile(&mut self) {
        if self.view().settings_tab() != SettingsTab::Profiles {
            return self.inform("Harness profiles have a tab of their own".to_owned());
        }
        let harnesses = self.settings.harnesses.iter().flatten();
        let choices: Vec<Json> = harnesses
            .map(|it| json!({ "const": it.id, "description": it.name }))
            .collect();
        let what = "The Harness it runs.";
        let schema = match choices.is_empty() {
            true => json!({ "type": "string", "description": what }),
            false => json!({ "oneOf": choices, "description": what }),
        };
        let fields = vec![
            Field::name("slug", "What the settings call it, such as work.", ""),
            Field::new("harness", &schema, None, false),
        ];
        let title = "Add a Harness profile".to_owned();
        let scope = Scope::Environment;
        self.open_form(&scope, title, fields, Purpose::AddProfile, String::new());
    }

    /// Opens the form for the selected Harness profile's new slug.
    pub(in crate::app) fn rename_profile(&mut self) {
        let Some(Profile { slug, .. }) = self.configured_profile() else {
            return;
        };
        let what = "Threads and settings that name it follow.";
        let field = Field::name("slug", what, &slug);
        let title = format!("Rename the profile {slug}");
        let purpose = Purpose::RenameProfile(slug);
        self.open_form(
            &Scope::Environment,
            title,
            vec![field],
            purpose,
            String::new(),
        );
    }

    /// The selected Harness profile, if it is in the settings. Otherwise it says why not.
    fn configured_profile(&mut self) -> Option<Profile> {
        let profile = self.selected_profile()?;
        if !profile.is_configured {
            self.inform(format!("{} comes with Stead, so it stays", profile.slug));
            return None;
        }
        Some(profile)
    }

    fn ask_to_remove(&mut self, profile: &Profile) {
        if self.configured_profile().is_none() {
            return;
        }
        let slug = profile.slug.clone();
        let title = format!("Remove the profile {slug}?");
        let help = "Its settings go from steady.toml. Its secrets stay in the store.";
        let purpose = Purpose::RemoveProfile(slug);
        self.open_form(
            &Scope::Environment,
            title,
            Vec::new(),
            purpose,
            help.to_owned(),
        );
    }

    /// Signs in to the Harness of the selected profile.
    pub(in crate::app) fn sign_in(&mut self) -> Vec<Effect> {
        match self.selected_profile() {
            Some(profile) => self.sign_in_to(&profile),
            None => Vec::new(),
        }
    }

    fn sign_in_to(&mut self, profile: &Profile) -> Vec<Effect> {
        let slug = &profile.slug;
        if !profile.signs_in {
            self.inform(format!("Stead can't sign in to the Harness of {slug}"));
            return Vec::new();
        }
        if !self.view().reaches_steady() {
            self.fail("Steady can't be reached".to_owned());
            return Vec::new();
        }
        self.inform(format!("Starting the sign-in of {slug}…"));
        vec![Effect::Request(RequestBody::ProfileSignIn {
            profile: slug.clone(),
        })]
    }

    /// Saves the open form, unless something in it is wrong.
    pub(in crate::app) fn save_form(&mut self) -> Vec<Effect> {
        if self.settings.writing.is_some() {
            self.tell_form(UNANSWERED.to_owned());
            return Vec::new();
        }
        let Some(Popup::Form(form)) = &mut self.popup else {
            return Vec::new();
        };
        // It waits for the file to be read again.
        let Some(base) = form.base.clone() else {
            return Vec::new();
        };
        if matches!(base, Base::Steady(_)) && self.settings.is_behind(&Scope::Environment) {
            self.tell_form(BEHIND.to_owned());
            return Vec::new();
        }
        let Some(answers) = form.answers() else {
            return Vec::new();
        };
        let form = form.clone();
        match self.plan(&form, answers) {
            Ok((scope, plan)) => self.write(&scope, base, plan, Some(form.id)),
            Err(problem) => {
                self.tell_form(problem);
                Vec::new()
            }
        }
    }

    fn tell_form(&mut self, message: String) {
        if let Some(Popup::Form(form)) = &mut self.popup {
            form.message = Some(one_line(&message));
        }
    }

    /// What to do for a form with these answers, or what is wrong with them.
    fn plan(&self, form: &Form, mut answers: Vec<Option<Answer>>) -> Result<(Scope, Plan), String> {
        let text = |answer: &Option<Answer>| match answer {
            Some(Answer::Value(Json::String(text))) => text.trim().to_owned(),
            _ => String::new(),
        };
        // One value as it is, and more as a table.
        let whole = |scope: &Scope, path: Vec<String>, is_table, fields: &[Field], answers| {
            let answers: Vec<Option<Answer>> = answers;
            let answer = match is_table {
                false => answers.into_iter().next().flatten(),
                true => {
                    let own = self.settings.own(scope);
                    let old = own.and_then(|it| lookup_json(it, &path));
                    Some(Answer::Value(table_of(fields, answers, old)))
                }
            };
            match answer {
                Some(Answer::Secret(value)) => {
                    let name = self.settings.secret_name(scope, &path);
                    let mut plan = Plan::set(path, json!({ "secret": name }));
                    plan.secret = Some((name, value));
                    plan
                }
                Some(Answer::Value(value)) => Plan::set(path, value),
                None => Plan::clear(vec![path]),
            }
        };
        Ok(match &form.purpose {
            Purpose::Set(scope, setting) => {
                let path = setting.path.clone();
                let is_table = !matches!(&form.fields[..], [field] if field.name.is_empty());
                let plan = whole(scope, path, is_table, &form.fields, answers);
                (scope.clone(), plan)
            }
            Purpose::AddEntry(scope, setting) => {
                let name = text(&answers.remove(0));
                let path = under(&setting.path, &name);
                let own = self.settings.own(scope);
                if own.is_some_and(|it| lookup_json(it, &path).is_some()) {
                    return Err(format!("{} is there already", dotted(&path)));
                }
                let entry = schema::entry(&setting.schema).filter(|it| !schema::is_secret(it));
                let is_table = entry.and_then(schema::table).is_some();
                let plan = whole(scope, path, is_table, &form.fields[1..], answers);
                (scope.clone(), plan)
            }
            Purpose::PutItem(scope, setting, old) => {
                let item = table_of(&form.fields, answers, old.as_ref());
                let mut items = self.settings.items(scope, setting);
                // The list may have changed since, so its place is where it is now. If the item has
                // changed too, it is the one with the same path or key, which comes first in each.
                let first = form.fields.first().map_or("", |field| &field.name);
                let is_same = |it: &Json| old.as_ref().is_some_and(|old| it[first] == old[first]);
                let at = items.iter().position(|it| Some(it) == old.as_ref());
                let at = at.or_else(|| items.iter().position(is_same));
                match at {
                    Some(at) => items[at] = item,
                    None => items.push(item),
                }
                let plan = Plan::set(setting.path.clone(), items.into());
                (scope.clone(), plan)
            }
            Purpose::Preset => {
                let chosen = text(&answers[0]);
                let preset = PRESETS.iter().find(|(name, ..)| *name == chosen);
                let values = preset.map(|(_, _, values)| *values).unwrap_or_default();
                let changes = COVERED.iter().zip(values).map(|(name, value)| {
                    let path = ["conversation", name].map(str::to_owned).to_vec();
                    Change::Set(path, value.into())
                });
                let plan = Plan {
                    changes: changes.collect(),
                    ..Plan::default()
                };
                (Scope::Device, plan)
            }
            Purpose::AddProfile => {
                let (slug, harness) = (text(&answers[0]), text(&answers[1]));
                let add = SettingsEdit::AddProfile { slug: slug.clone() };
                let mut plan = Plan {
                    profiles: vec![add],
                    profile: Some(slug.clone()),
                    ..Plan::default()
                };
                // Otherwise the slug says it.
                if harness != slug {
                    let path = vec!["harness".to_owned()];
                    plan.changes.push(Change::Set(path, harness.into()));
                }
                (Scope::Profile(slug), plan)
            }
            Purpose::RenameProfile(from) => {
                let to = text(&answers[0]);
                let rename = SettingsEdit::RenameProfile {
                    from: from.clone(),
                    to: to.clone(),
                };
                let plan = Plan {
                    profiles: vec![rename],
                    profile: Some(to.clone()),
                    ..Plan::default()
                };
                (Scope::Profile(to), plan)
            }
            Purpose::RemoveProfile(slug) => {
                let remove = SettingsEdit::RemoveProfile { slug: slug.clone() };
                let plan = Plan {
                    profiles: vec![remove],
                    ..Plan::default()
                };
                (Scope::Profile(slug.clone()), plan)
            }
        })
    }

    /// Makes an edit that needs no form, for the version of the file that shows.
    fn write_now(&mut self, scope: &Scope, plan: Plan) -> Vec<Effect> {
        if self.settings.writing.is_some() {
            self.inform(UNANSWERED.to_owned());
            return Vec::new();
        }
        match self.settings.base(scope) {
            Some(base) => self.write(scope, base, plan, None),
            None => Vec::new(),
        }
    }

    fn write(&mut self, scope: &Scope, base: Base, plan: Plan, form: Option<u64>) -> Vec<Effect> {
        let mut writing = Writing {
            form,
            scope: scope.clone(),
            then: None,
            note: plan.note,
            profile: plan.profile,
        };
        let effect = match base {
            Base::Device(revision) => {
                let edits = plan.changes.into_iter().map(|change| match change {
                    Change::Set(path, value) => Ok(Edit::set(path, value::from_json(&value)?)),
                    Change::Clear(path) => Ok(Edit::remove(path)),
                });
                match edits.collect::<Result<Vec<_>, String>>() {
                    Ok(edits) => Effect::Configure {
                        base: Some(revision),
                        edits,
                    },
                    Err(problem) => {
                        self.not_written(form, problem);
                        return Vec::new();
                    }
                }
            }
            Base::Steady(base) => {
                if !self.view().reaches_steady() {
                    self.not_written(form, "Steady can't be reached".to_owned());
                    return Vec::new();
                }
                let changes = plan.changes.into_iter().map(|change| match change {
                    Change::Set(key, value) => SettingsEdit::Set {
                        scope: scope.steadys(),
                        key,
                        value,
                    },
                    Change::Clear(key) => SettingsEdit::Clear {
                        scope: scope.steadys(),
                        key,
                    },
                });
                let edits: Vec<_> = plan.profiles.into_iter().chain(changes).collect();
                let edit = RequestBody::SettingsEdit { base, edits };
                Effect::Request(match plan.secret {
                    Some((name, value)) => {
                        let is_in_use = self.settings.names_secret(&name);
                        let value = SecretText(value);
                        let set = RequestBody::SecretSet { name, value };
                        // The file has to have its new reference's secret from the start. One that
                        // is in use is only replaced once the file turns out not to have changed.
                        let (first, then) = if is_in_use { (edit, set) } else { (set, edit) };
                        writing.then = Some(then);
                        first
                    }
                    None => edit,
                })
            }
        };
        self.settings.writing = Some(writing);
        vec![effect]
    }

    /// Takes Steady's answer to an edit of the settings, or to the secret that goes before it.
    pub(super) fn edit_answered(&mut self, body: &RequestBody, outcome: Outcome) -> Vec<Effect> {
        let Some(mut writing) = self.settings.writing.take() else {
            return Vec::new();
        };
        match outcome {
            Outcome::Result(result) => {
                if let ResponseBody::SettingsWritten { revision } = result {
                    self.took_edit(body, revision);
                }
                if let Some(then) = writing.then.take() {
                    self.settings.writing = Some(writing);
                    return vec![Effect::Request(then)];
                }
                self.written(writing)
            }
            Outcome::Error(error) if error.code == ErrorCode::SettingsConflict => {
                self.settings.is_text_due = true;
                self.conflicted(&writing);
                Vec::new()
            }
            Outcome::Error(error) => {
                self.not_written(writing.form, error.message);
                Vec::new()
            }
        }
    }

    /// Has what the file says after an edit asked for. The next edit is for this version already.
    fn took_edit(&mut self, body: &RequestBody, revision: SettingsRevision) {
        let settings = &mut self.settings;
        settings.is_text_due = true;
        if let Some(steadys) = &mut settings.steadys {
            steadys.revision = revision;
            steadys.is_behind = true;
        }
        let of_a_profile = |edit: &SettingsEdit| match edit {
            SettingsEdit::Set { scope, .. } | SettingsEdit::Clear { scope, .. } => {
                matches!(scope, SettingsScope::Profile { .. })
            }
            _ => true,
        };
        if let RequestBody::SettingsEdit { edits, .. } = body
            && edits.iter().any(of_a_profile)
        {
            settings.harnesses_due = later(self.now, SETTLE);
        }
    }

    /// Tells the app what came of an [`Effect::Configure`]. The version that `config.toml` has now
    /// came before it.
    pub fn configured(&mut self, result: Result<(), EditError>) -> Vec<Effect> {
        let Some(writing) = self
            .settings
            .writing
            .take_if(|it| it.scope == Scope::Device)
        else {
            if let Err(error) = result {
                self.fail(format!("config.toml wasn't changed: {error}"));
            }
            return Vec::new();
        };
        match result {
            Ok(()) => return self.written(writing),
            Err(EditError::Conflict) => {
                self.conflicted(&writing);
                self.renew_base();
            }
            Err(EditError::Refused(error)) => {
                self.not_written(writing.form, error.summary());
            }
            Err(error) => self.not_written(writing.form, error.to_string()),
        }
        Vec::new()
    }

    /// The form with this id, if it is still open.
    fn open_form_of(&mut self, id: Option<u64>) -> Option<&mut Form> {
        match &mut self.popup {
            Some(Popup::Form(form)) if Some(form.id) == id => Some(form),
            _ => None,
        }
    }

    fn written(&mut self, writing: Writing) -> Vec<Effect> {
        if self.open_form_of(writing.form).is_some() {
            self.leave_popup();
        }
        if let Some(note) = writing.note {
            self.inform(note);
        }
        let Some(slug) = writing
            .profile
            .filter(|_| self.view == Some(View::Settings))
        else {
            return Vec::new();
        };
        let group = profile_group(&slug);
        self.page_state.selection = Some(Target::Group(group.clone()));
        let folded = false;
        vec![self.remember(Memory::Folded { group, folded })]
    }

    /// Says that an edit wasn't made, in its form if that is still open.
    fn not_written(&mut self, form: Option<u64>, message: String) {
        if let Some(form) = self.open_form_of(form) {
            form.message = Some(one_line(&message));
            self.changed = true;
        } else {
            self.fail(message);
        }
    }

    /// Says that the file has changed since the version that an edit was for.
    fn conflicted(&mut self, writing: &Writing) {
        let file = writing.scope.file();
        if let Some(form) = self.open_form_of(writing.form) {
            form.base = None;
            form.message = Some(format!("{file} has changed. Reading it again…"));
            self.changed = true;
        } else {
            self.fail(format!(
                "{file} has changed, so nothing was written. Look again"
            ));
        }
    }

    /// Says in a form that waits for the file after a conflict why that can't be read.
    pub(super) fn tell_conflicted_form(&mut self, why: &str) {
        if let Some(Popup::Form(form)) = &mut self.popup
            && form.base.is_none()
        {
            form.message = Some(one_line(&format!(
                "steady.toml has changed, and it can't be read: {why}. Trying again…"
            )));
            self.changed = true;
        }
    }

    /// Gives a form that had a conflict the version of the file that shows now, so that saving it
    /// again writes over that.
    pub(super) fn renew_base(&mut self) {
        let Some(Popup::Form(form)) = &self.popup else {
            return;
        };
        if form.base.is_some() {
            return;
        }
        let (scope, setting) = match &form.purpose {
            Purpose::Set(scope, setting) => (scope.clone(), Some(setting)),
            Purpose::AddEntry(scope, _) | Purpose::PutItem(scope, ..) => (scope.clone(), None),
            Purpose::Preset => (Scope::Device, None),
            _ => (Scope::Environment, None),
        };
        // From the file rather than the rows, which on this tab may be of another scope.
        let own = self.settings.own(&scope);
        let now =
            setting.map(
                |setting| match own.and_then(|own| lookup_json(own, &setting.path)) {
                    None => " It doesn't set this now.".to_owned(),
                    Some(_) if setting.kind == Kind::Entry => " It is there now.".to_owned(),
                    Some(value) => {
                        format!(" It says {} now.", one_line(&shown(setting, Some(value))))
                    }
                },
            );
        let file = scope.file();
        let message = if self.settings.is_toml(&scope) {
            let now = now.unwrap_or_default();
            format!("{file} has changed since you opened this.{now} Save again to put yours in.")
        } else {
            format!(
                "{file} has changed since you opened this, and it isn't valid TOML now. Mend it, \
                 then save again."
            )
        };
        let base = self.settings.base(&scope);
        if let Some(Popup::Form(form)) = &mut self.popup {
            form.base = base;
            form.message = Some(message);
            self.changed = true;
        }
    }

    /// Closes the open popup. A form that was opened from the settings over the conversation goes
    /// back to them.
    pub(in crate::app) fn leave_popup(&mut self) {
        let back = matches!(&self.popup, Some(Popup::Form(form)) if form.is_over_conversation);
        self.close_popup();
        if back {
            self.open_popup(Popup::ConversationSettings);
        }
    }

    /// Puts the cursor of the open form in `cell`. A click on a choice that has it saves the form.
    pub(in crate::app) fn click_form(&mut self, cell: Cell) -> Vec<Effect> {
        let Some(Popup::Form(form)) = &mut self.popup else {
            return Vec::new();
        };
        match (form.focus(cell), cell) {
            (true, Cell::Choice(..)) => self.save_form(),
            _ => Vec::new(),
        }
    }

    /// Moves the selection in the settings over the conversation.
    pub(in crate::app) fn move_over_conversation(&mut self, to: Move) {
        let page = self.view().conversation_settings();
        self.settings.held_over_conversation = None;
        page.go(&mut self.settings.over_conversation, to);
    }

    /// Opens what is selected in the settings over the conversation.
    pub(in crate::app) fn open_over_conversation(&mut self) -> Vec<Effect> {
        let page = self.view().conversation_settings();
        let row = page.selected_row(self.settings.over_conversation.as_ref());
        match row.map(|row| row.id.clone()) {
            Some(id) => self.open_setting(&id),
            None => Vec::new(),
        }
    }

    /// Takes a click on the settings over the conversation. Nothing folds there.
    pub(in crate::app) fn click_over_conversation(&mut self, part: Part, line: u16) -> Vec<Effect> {
        if !matches!(part, Part::Row(_)) {
            return Vec::new();
        }
        let page = self.view().conversation_settings();
        let selection = &mut self.settings.over_conversation;
        let held = &mut self.settings.held_over_conversation;
        match page.click(selection, held, part, line) {
            Some(PageOutcome::Open(id)) => self.open_setting(&id),
            _ => Vec::new(),
        }
    }
}
