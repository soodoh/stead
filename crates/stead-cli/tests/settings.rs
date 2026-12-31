//! The Settings View, against a scripted fake Steady that keeps a `steady.toml` with revisions: what
//! each tab shows, and what editing sends and saves.

mod common;

use std::sync::{Arc, Mutex};

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::{ENVIRONMENT_ID, FakeSteady};
use common::open_thread::{
    Log, THREAD, assert_hides, assert_shows, click_on, completed, create, find, is_snapshot,
    set_turn, started, text, user,
};
use common::terminal_pane::is_change;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};
use stead_cli::config::{ClientState, ProjectKey, View};
use stead_client::ClientEvent;
use stead_protocol::harness::HarnessInfo;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::settings::{SettingsEdit, SettingsRevision, SettingsScope};
use stead_protocol::terminal::TerminalId;

type Driver = AppDriver<SteadTui>;

const REPOSITORY: &str = "/work/stead";

/// What Stead adds to a prompt, as the fake Steady tells it.
const INSTRUCTIONS: &str = "# Stead\n\nYou are running in Stead.";

/// The Environment's file, and what it says after each of the next edits.
#[derive(Default)]
struct File {
    text: String,
    revision: u32,
    next: Vec<String>,
    /// Why it can't be read, while it can't.
    unreadable: Option<String>,
}

impl File {
    fn revision(&self) -> SettingsRevision {
        SettingsRevision::new(format!("r{}", self.revision))
    }

    fn write(&mut self, text: &str) {
        self.text = text.to_owned();
        self.revision += 1;
    }
}

struct Steady {
    fake: FakeSteady,
    file: Arc<Mutex<File>>,
    harnesses: Arc<Mutex<Value>>,
}

/// The schema of the real Steady, with the setting for Stead's instructions, which it gets with
/// #498.
fn schema() -> Value {
    let golden = include_str!("../../stead-daemon/tests/golden/settings/schema.json");
    let mut schema: Value = serde_json::from_str(golden).unwrap();
    schema["properties"]["profiles"]["additionalProperties"]["properties"]["instructions"] = json!({
        "type": "object",
        "description": "What Stead tells the agent.",
        "properties": { "stead": {
            "type": "boolean",
            "description": "Tell the agent that it runs in Stead, and how to use it.",
            "default": true,
        } },
    });
    schema
}

/// Claude with a profile of its own and one for work, and Gemini CLI, which isn't there.
fn harnesses() -> Value {
    let claude = |version: &str| json!({ "type": "found", "path": "/usr/bin/claude", "version": version, "tested": true });
    json!([
        {
            "id": "claude",
            "name": "Claude Code",
            "binary": claude("2.1.354"),
            "tested_versions": "2.1.354",
            "signs_in": true,
            "profiles": [
                {
                    "slug": "claude",
                    "configured": false,
                    "enabled": true,
                    "binary": claude("2.1.354"),
                    "instructions": INSTRUCTIONS,
                },
                {
                    "slug": "work",
                    "name": "Work",
                    "configured": true,
                    "enabled": true,
                    "binary": claude("2.1.354"),
                },
            ],
        },
        {
            "id": "gemini",
            "name": "Gemini CLI",
            "binary": { "type": "missing", "looked_for": "gemini" },
            "signs_in": false,
            "profiles": [{
                "slug": "gemini",
                "configured": false,
                "enabled": true,
                "binary": { "type": "missing", "looked_for": "gemini" },
            }],
        },
    ])
}

impl Steady {
    /// One whose `steady.toml` says `text`, with the Project `stead`.
    fn new(text: &str) -> Self {
        let fake = FakeSteady::new();
        let project = json!({ "path": REPOSITORY, "title": "stead" });
        fake.upsert_index_record("project", "stead", project);
        let file = Arc::new(Mutex::new(File {
            text: text.to_owned(),
            ..File::default()
        }));
        let harness_list = Arc::new(Mutex::new(harnesses()));
        let (held, listed) = (Arc::clone(&file), Arc::clone(&harness_list));
        fake.respond_with(move |body, _| {
            let mut file = held.lock().unwrap();
            Some(Outcome::Result(match body {
                RequestBody::SettingsSchema => ResponseBody::SettingsSchema { schema: schema() },
                RequestBody::SettingsText if file.unreadable.is_some() => {
                    return Some(Outcome::Error(RequestError {
                        code: ErrorCode::SettingsFileFailed,
                        message: file.unreadable.clone().unwrap(),
                        details: None,
                    }));
                }
                RequestBody::SettingsText => ResponseBody::SettingsText {
                    revision: file.revision(),
                    text: file.text.clone(),
                },
                RequestBody::SettingsEdit { base, .. } if *base != file.revision() => {
                    return Some(Outcome::Error(RequestError {
                        code: ErrorCode::SettingsConflict,
                        message: "steady.toml has changed".to_owned(),
                        details: None,
                    }));
                }
                RequestBody::SettingsEdit { .. } => {
                    let text = file.next.remove(0);
                    file.write(&text);
                    ResponseBody::SettingsWritten {
                        revision: file.revision(),
                    }
                }
                RequestBody::SecretSet { .. } => ResponseBody::SecretSet,
                RequestBody::HarnessList => {
                    let harnesses: Vec<HarnessInfo> =
                        serde_json::from_value(listed.lock().unwrap().clone()).unwrap();
                    ResponseBody::HarnessList { harnesses }
                }
                _ => return None,
            }))
        });
        Self {
            fake,
            file,
            harnesses: harness_list,
        }
    }

    /// Has the file say `text` after the next edit.
    fn expect(&self, text: &str) {
        self.file.lock().unwrap().next.push(text.to_owned());
    }

    /// Something else writes the file.
    fn write(&self, text: &str) {
        self.file.lock().unwrap().write(text);
    }

    /// The edits that were sent, each request's on its own, without the ones that were refused for
    /// their base.
    fn edits(&self) -> Vec<Vec<SettingsEdit>> {
        let requests = self.fake.requests().into_iter();
        let edits = requests.filter_map(|request| match request.body {
            RequestBody::SettingsEdit { edits, .. } => Some(edits),
            _ => None,
        });
        edits.collect()
    }

    fn count(&self, matches: fn(&RequestBody) -> bool) -> usize {
        let requests = self.fake.requests();
        requests.iter().filter(|it| matches(&it.body)).count()
    }
}

fn is_index(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::EnvironmentIndexSnapshot { .. })
}

fn is_answer(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::Response { .. }) && !common::is_view_response(event)
}

fn project() -> ProjectKey {
    ProjectKey::One {
        environment_id: ENVIRONMENT_ID.parse().unwrap(),
        project_id: "stead".to_owned(),
    }
}

/// The TUI on this tab of the Settings View, in the Project `stead`, with this `config.toml`.
fn start_with(steady: &Steady, tab: &str, config: &str) -> Driver {
    let state = ClientState {
        last_project: Some(project()),
        last_views: [(project(), View::NeedsYou)].into(),
        page_tabs: [("settings".to_owned(), tab.to_owned())].into(),
        ..ClientState::default()
    };
    let tui = SteadTui::on_device("/tmp", state);
    let mut driver = AppDriver::new(tui, steady.fake.client());
    if !config.is_empty() {
        driver.save_config(config);
    }
    driver.tick();
    driver.wait_for(is_index);
    click_on(&mut driver, "⚙ Settings");
    let answers = match tab {
        "environment" | "project" => 2,
        "profiles" => 3,
        _ => 0,
    };
    for _ in 0..answers {
        driver.wait_for(is_answer);
    }
    driver
}

fn start(steady: &Steady, tab: &str) -> Driver {
    start_with(steady, tab, "")
}

fn typed(driver: &mut Driver, text: &str) {
    for key in text.chars() {
        driver.key(KeyCode::Char(key));
    }
}

/// Moves down to the row or the group whose line has `text`.
#[track_caller]
fn go_to(driver: &mut Driver, text: &str) {
    for _ in 0..200 {
        let screen = driver.screen();
        if screen
            .lines()
            .any(|line| line.contains('›') && line.contains(text))
        {
            return;
        }
        driver.key(KeyCode::Char('j'));
    }
    panic!("nothing selected has {text:?}:\n{}", driver.screen());
}

/// The line on the screen that has `text`.
#[track_caller]
fn line(driver: &Driver, text: &str) -> String {
    let row = find(driver, text).y;
    let screen = driver.screen();
    screen.lines().nth(row.into()).unwrap().to_owned()
}

fn set(scope: SettingsScope, key: &[&str], value: Value) -> SettingsEdit {
    SettingsEdit::Set {
        scope,
        key: key.iter().map(|it| (*it).to_owned()).collect(),
        value,
    }
}

fn clear(scope: SettingsScope, key: &[&str]) -> SettingsEdit {
    SettingsEdit::Clear {
        scope,
        key: key.iter().map(|it| (*it).to_owned()).collect(),
    }
}

fn for_project() -> SettingsScope {
    SettingsScope::Project {
        repo_path: REPOSITORY.to_owned(),
    }
}

fn for_profile(slug: &str) -> SettingsScope {
    SettingsScope::Profile {
        slug: slug.to_owned(),
    }
}

/// Settings from every scope, and credentials kept in each way.
const FULL: &str = r#"
text_generation = { profile = "claude", model = "haiku" }

[threads]
default_access = "auto"
default_model = { profile = "claude", model = "opus", options = { effort = "high", fast = true } }

[settle]
after_days = 3

[notifications.webhook]
url = "https://ntfy.sh/me"
headers = { Authorization = "Bearer 123", Trace = { secret = "trace" }, Site = { env = "SITE" } }

[projects."/work/stead"]
threads.default_access = "supervised"
worktree.setup_command = "bun install"

[profiles.work]
harness = "claude"
name = "Work"
env = { API_KEY = { secret = "work" }, REGION = "eu" }

[profiles.odd]
harness = "nobody"
"#;

/// Feeds the driver this many answers.
fn take_answers(driver: &mut Driver, count: usize) {
    for _ in 0..count {
        driver.wait_for(is_answer);
    }
}

/// Settings of this Device that differ from the defaults.
const CONFIG: &str = "\
# Mine
confirm_destructive = false

[conversation]
thinking = 'show' # all of it
output_lines = 8

[harness.claude]
label = 'cc'

[keys.sidebar]
n = 'new_thread'

[[keys.command]]
key = 'prefix g'
command = 'lazygit'
";

#[test]
fn every_tab_shows_its_settings_with_their_values_and_sources() {
    let steady = Steady::new(FULL);
    for tab in [
        "environment",
        "project",
        "profiles",
        "conversation",
        "appearance",
        "keys",
        "device",
    ] {
        let mut driver = start_with(&steady, tab, CONFIG);
        assert_app_snapshots!(driver, format!("tab_{tab}"));
    }
}

#[test]
fn tabs_turn_and_the_open_one_is_remembered() {
    let steady = Steady::new("");
    let mut driver = start(&steady, "keys");
    driver.key(KeyCode::Tab);
    assert_shows(&driver, "confirm_destructive");
    assert_eq!(driver.app().remembered().page_tabs["settings"], "device");
    // Around the end, back to Steady's.
    driver.key(KeyCode::Tab);
    take_answers(&mut driver, 2);
    assert_shows(&driver, "allowed_origins");
    click_on(&mut driver, " Conversation ");
    assert_shows(&driver, "output_lines");
}

#[test]
fn the_detail_lists_every_scope_and_marks_the_one_that_wins() {
    let steady = Steady::new(FULL);
    let mut driver = start(&steady, "project");
    go_to(&mut driver, "default_access");
    assert_shows(&driver, "supervised · Project");
    assert_shows(&driver, "● Project      supervised");
    assert_shows(&driver, "○ Environment  auto");
    assert_shows(&driver, "○ default      full_access");
    go_to(&mut driver, "after_days");
    // It has its old name, `settle.after_days`, in the file.
    assert_shows(&driver, "3 · Environment");
    assert_shows(&driver, "● Environment  3");
    go_to(&mut driver, "on_pr_close");
    assert_shows(&driver, "on · default");
    assert_shows(&driver, "● default      on");

    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "default_access");
    assert_shows(&driver, "auto · Environment");
    // The open Project's own value wins there, and this tab changes the Environment's.
    assert_shows(&driver, "● Project      supervised");
    assert_shows(&driver, "○ Environment  auto");
    assert_app_snapshots!(driver, "overridden");
}

#[test]
fn what_a_form_does_not_show_stays_in_its_table() {
    let steady = Steady::new("[threads]\ndefault_model = { profile = 'pi', later = 1 }\n");
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "default_model");
    driver.key(KeyCode::Enter);
    typed(&mut driver, "2");
    steady.expect("");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    let expected = json!({ "profile": "pi2", "later": 1 });
    let expected = set(
        SettingsScope::Environment,
        &["threads", "default_model"],
        expected,
    );
    assert_eq!(steady.edits(), [[expected]]);
}

#[test]
fn a_boolean_turns_on_and_off_in_place() {
    let steady = Steady::new("");
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "fetch_base");
    steady.expect("[worktree]\nfetch_base = false\n");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    let expected = set(
        SettingsScope::Environment,
        &["worktree", "fetch_base"],
        json!(false),
    );
    assert_eq!(steady.edits(), [[expected]]);
    assert!(line(&driver, "fetch_base").contains("off · Environment"));

    let mut driver = start_with(&steady, "device", CONFIG);
    go_to(&mut driver, "confirm_destructive");
    driver.key(KeyCode::Enter);
    assert!(line(&driver, "confirm_destructive").contains("on · config.toml"));
    assert_eq!(
        driver.saved_config(),
        CONFIG.replace("confirm_destructive = false", "confirm_destructive = true")
    );
}

#[test]
fn a_value_is_edited_in_a_form_that_goes_by_the_schema() {
    let steady = Steady::new("");
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "oom_score_adj");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "› 500");
    driver.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    typed(&mut driver, "many");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "must be an integer");
    driver.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    typed(&mut driver, "1001");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "must be at most 1000");
    assert_app_snapshots!(driver, "form_error");
    assert_eq!(steady.edits(), [] as [Vec<SettingsEdit>; 0]);

    driver.key(KeyCode::Backspace);
    steady.expect("[harness]\noom_score_adj = 100\n");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    let expected = set(
        SettingsScope::Environment,
        &["harness", "oom_score_adj"],
        json!(100),
    );
    assert_eq!(steady.edits(), [[expected]]);
    assert!(line(&driver, "oom_score_adj").contains("100 · Environment"));

    // A length of time has a pattern.
    go_to(&mut driver, "fetch_interval");
    driver.key(KeyCode::Enter);
    typed(&mut driver, "x");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "doesn't have the right form");
    driver.key(KeyCode::Esc);
    assert_hides(&driver, "right form");
    assert_eq!(steady.edits().len(), 1);
}

#[test]
fn a_choice_shows_what_each_value_means() {
    let steady = Steady::new("");
    let mut driver = start(&steady, "conversation");
    go_to(&mut driver, "tools");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "(•) group");
    assert_app_snapshots!(driver, "choice");
    driver.key(KeyCode::Down);
    driver.key(KeyCode::Down);
    driver.key(KeyCode::Enter);
    assert_eq!(
        driver.saved_config(),
        "[conversation]\ntools = \"failed\"\n"
    );
    assert!(line(&driver, "tools").contains("failed · config.toml"));

    // By mouse, a second click on a choice takes it.
    driver.key(KeyCode::Enter);
    click_on(&mut driver, "( ) list");
    assert_shows(&driver, "› ( ) list");
    click_on(&mut driver, "( ) list");
    assert_eq!(driver.saved_config(), "[conversation]\ntools = \"list\"\n");
}

#[test]
fn a_list_and_a_text_with_a_cursor_are_edited() {
    let steady = Steady::new("");
    let mut driver = start(&steady, "device");
    go_to(&mut driver, "collapse");
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Down);
    typed(&mut driver, "*.sna");
    driver.key(KeyCode::Left);
    driver.key(KeyCode::Left);
    driver.key(KeyCode::Left);
    driver.key(KeyCode::End);
    typed(&mut driver, "p");
    driver.key(KeyCode::Enter);
    assert_eq!(
        driver.saved_config(),
        "[diff]\ncollapse = [\"*.lock\", \"*.snap\"]\n"
    );
    go_to(&mut driver, "groups");
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Down);
    driver.key(KeyCode::Down);
    driver.key(KeyCode::Down);
    typed(&mut driver, "pinned");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "pinned isn't one of the choices");
    assert_shows(&driver, "Any of drafts, active,");
}

#[test]
fn a_project_override_is_added_and_cleared() {
    let steady = Steady::new("[archive]\nafter_days = 3\n");
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "after_days");
    assert_shows(&driver, "o override");
    driver.key(KeyCode::Char('o'));
    assert_shows(&driver, "archive.after_days for stead");
    typed(&mut driver, "0");
    let overridden =
        "[archive]\nafter_days = 3\n[projects.\"/work/stead\".archive]\nafter_days = 30\n";
    steady.expect(overridden);
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    let expected = set(for_project(), &["archive", "after_days"], json!(30));
    assert_eq!(steady.edits(), [[expected]]);
    assert_shows(&driver, "● Project      30");

    driver.key(KeyCode::Tab);
    go_to(&mut driver, "after_days");
    assert!(line(&driver, "after_days").contains("30 · Project"));
    assert_app_snapshots!(driver, "override");
    steady.expect("[archive]\nafter_days = 3\n");
    driver.key(KeyCode::Char('x'));
    take_answers(&mut driver, 2);
    let expected = clear(for_project(), &["archive", "after_days"]);
    assert_eq!(steady.edits()[1], [expected]);
    assert!(line(&driver, "after_days").contains("3 · Environment"));

    // There is nothing left to clear.
    driver.key(KeyCode::Char('x'));
    assert_shows(&driver, "archive.after_days isn't set here");
    assert_eq!(steady.edits().len(), 2);
}

#[test]
fn only_what_a_project_can_have_is_overridden() {
    let steady = Steady::new("");
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "shell");
    assert_hides(&driver, "o override");
    driver.key(KeyCode::Char('o'));
    assert_shows(&driver, "terminal.shell is the same for every Project");
    // A boolean toggles for the Project from its own tab.
    driver.key(KeyCode::Tab);
    go_to(&mut driver, "on_pr_close");
    steady.expect("[projects.\"/work/stead\"]\narchive.on_pr_close = false\n");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    let expected = set(for_project(), &["archive", "on_pr_close"], json!(false));
    assert_eq!(steady.edits(), [[expected]]);
    assert!(line(&driver, "on_pr_close").contains("off · Project"));
}

#[test]
fn the_default_models_options_are_rows_of_a_name_and_a_value() {
    let steady = Steady::new(FULL);
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "default_model");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "effort");
    assert_shows(&driver, "= high");
    assert_shows(&driver, "= true");
    // The profile, the model and the two pairs come before the empty one.
    for _ in 0..6 {
        driver.key(KeyCode::Tab);
    }
    typed(&mut driver, "ultracode");
    driver.key(KeyCode::Tab);
    typed(&mut driver, "false");
    assert_app_snapshots!(driver, "model_options");
    steady.expect("");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    let model = json!({
        "profile": "claude",
        "model": "opus",
        "options": { "effort": "high", "fast": true, "ultracode": false },
    });
    let expected = set(
        SettingsScope::Environment,
        &["threads", "default_model"],
        model,
    );
    assert_eq!(steady.edits(), [[expected]]);
}

#[test]
fn a_credential_goes_to_the_secret_store_and_never_shows() {
    let steady = Steady::new("[profiles.agy]\nname = 'Mine'\n");
    let mut driver = start(&steady, "profiles");
    go_to(&mut driver, "agy ·");
    driver.key(KeyCode::Enter);
    go_to(&mut driver, "api_key");
    driver.key(KeyCode::Enter);
    typed(&mut driver, "hunter2");
    assert_hides(&driver, "hunter2");
    assert_shows(&driver, "•••••••");
    assert_shows(&driver, "in Steady's secret store");
    assert_app_snapshots!(driver, "secret_form");
    steady.expect("[profiles.agy]\nname = 'Mine'\napi_key = { secret = 'profiles.agy.api_key' }\n");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 3);
    let request = steady
        .fake
        .wait_for_request(|body| matches!(body, RequestBody::SecretSet { .. }));
    let RequestBody::SecretSet { name, value } = request.body else {
        unreachable!();
    };
    assert_eq!(
        (name.as_str(), value.0.as_str()),
        ("profiles.agy.api_key", "hunter2")
    );
    let reference = json!({ "secret": "profiles.agy.api_key" });
    let expected = set(for_profile("agy"), &["api_key"], reference);
    assert_eq!(steady.edits(), [[expected]]);
    assert!(line(&driver, "api_key").contains("••••••"));
    assert_shows(
        &driver,
        "● Environment  •••••• (secret profiles.agy.api_key)",
    );
    assert_app_snapshots!(driver, "masked_secret");

    // The file loses the reference. The store keeps the secret.
    steady.expect("[profiles.agy]\nname = 'Mine'\n");
    driver.key(KeyCode::Char('x'));
    take_answers(&mut driver, 2);
    assert_eq!(steady.edits()[1], [clear(for_profile("agy"), &["api_key"])]);
    assert_shows(&driver, "`stead secret rm profiles.agy.api_key`");
}

#[test]
fn each_header_is_a_credential() {
    let steady = Steady::new(FULL);
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "webhook.headers.Authorization");
    assert_hides(&driver, "Bearer");
    assert!(line(&driver, "webhook.headers.Authorization").contains("•••••• · Environment"));
    go_to(&mut driver, "webhook.headers.Site");
    assert!(line(&driver, "webhook.headers.Site").contains("$SITE · Environment"));
    driver.key(KeyCode::Char('k'));
    // One that has a name in the store keeps it.
    go_to(&mut driver, "webhook.headers.Trace");
    driver.key(KeyCode::Enter);
    typed(&mut driver, "new");
    steady.expect(FULL);
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 3);
    let is_it =
        |body: &RequestBody| matches!(body, RequestBody::SecretSet { name, .. } if name == "trace");
    steady.fake.wait_for_request(is_it);
    // It has a reference already, so the edit comes first, which the file could refuse.
    let order: Vec<_> = steady
        .fake
        .requests()
        .into_iter()
        .map(|it| it.body)
        .collect();
    let edit = order
        .iter()
        .position(|it| matches!(it, RequestBody::SettingsEdit { .. }));
    assert!(edit < order.iter().position(is_it), "{order:?}");
    // The headers' own row adds one, here from a variable of Steady's.
    driver.key(KeyCode::Char('k'));
    driver.key(KeyCode::Char('k'));
    driver.key(KeyCode::Enter);
    typed(&mut driver, "Token");
    driver.key(KeyCode::Tab);
    typed(&mut driver, "hunter2");
    driver.key(KeyCode::Tab);
    driver.key(KeyCode::Right);
    assert_shows(&driver, "in this variable of Steady's own environment ›");
    // What was meant to be a secret neither shows now nor stays for the file.
    assert_hides(&driver, "hunter2");
    driver.key(KeyCode::BackTab);
    typed(&mut driver, "sk-123");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "isn't the name of a variable");
    driver.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    typed(&mut driver, "NTFY");
    steady.expect(FULL);
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    let expected = set(
        SettingsScope::Environment,
        &["notifications", "webhook", "headers", "Token"],
        json!({ "env": "NTFY" }),
    );
    assert_eq!(steady.edits()[1], [expected]);
}

#[test]
fn a_stored_credential_stays_when_the_file_has_changed() {
    let text = "[profiles.agy]\napi_key = { secret = 'mine' }\n";
    let steady = Steady::new(text);
    let mut driver = start(&steady, "profiles");
    go_to(&mut driver, "agy ·");
    driver.key(KeyCode::Enter);
    go_to(&mut driver, "api_key");
    driver.key(KeyCode::Enter);
    typed(&mut driver, "hunter2");
    steady.write(&format!("# Changed\n{text}"));
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    assert_shows(&driver, "steady.toml has changed since you opened this.");
    assert_shows(&driver, "› •••••••");
    let sets = |body: &RequestBody| matches!(body, RequestBody::SecretSet { .. });
    assert_eq!(steady.count(sets), 0);
    steady.expect(text);
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 3);
    assert_eq!(steady.count(sets), 1);
    assert_hides(&driver, "has changed");
}

#[test]
fn the_answer_to_a_form_that_was_left_leaves_the_next_one_alone() {
    let steady = Steady::new("[archive]\nafter_days = 3\n");
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "after_days");
    driver.key(KeyCode::Enter);
    typed(&mut driver, "0");
    steady.write("[archive]\nafter_days = 5\n");
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Esc);
    go_to(&mut driver, "branch_prefix");
    driver.key(KeyCode::Enter);
    typed(&mut driver, "/me");
    take_answers(&mut driver, 2);
    assert_shows(&driver, "› stead/me");
    assert_hides(&driver, "since you opened this");
    assert_shows(&driver, "worktree.branch_prefix");
}

#[test]
fn a_webhook_is_set_up_and_removed_whole() {
    let steady = Steady::new("");
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "webhook");
    assert_hides(&driver, "webhook.url");
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "is needed");
    typed(&mut driver, "https://ntfy.sh/me");
    let text = "[notifications.webhook]\nurl = 'https://ntfy.sh/me'\n";
    steady.expect(text);
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    let value = json!({ "url": "https://ntfy.sh/me" });
    let key = ["notifications", "webhook"];
    let expected = set(SettingsScope::Environment, &key, value);
    assert_eq!(steady.edits(), [[expected]]);
    driver.key(KeyCode::Char('j'));
    assert_shows(&driver, "webhook.url");
    driver.key(KeyCode::Char('k'));
    steady.expect("");
    driver.key(KeyCode::Char('x'));
    take_answers(&mut driver, 2);
    assert_eq!(steady.edits()[1], [clear(SettingsScope::Environment, &key)]);
    assert_hides(&driver, "webhook.url");
}

#[test]
fn an_item_that_changed_meanwhile_is_not_added_again() {
    let root =
        |path: &str, depth: u8| format!("[[projects.roots]]\npath = '{path}'\ndepth = {depth}\n");
    let steady = Steady::new(&(root("/play", 1) + &root("/work", 1)));
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "roots[2]");
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Tab);
    driver.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    typed(&mut driver, "3");
    // It moves, and changes too.
    steady.write(&(root("/work", 2) + &root("/play", 1)));
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    steady.expect("");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    let roots = json!([{ "path": "/work", "depth": 3 }, { "path": "/play", "depth": 1 }]);
    let expected = set(SettingsScope::Environment, &["projects", "roots"], roots);
    assert_eq!(steady.edits()[1], [expected]);
}

#[test]
fn two_changes_in_a_row_are_no_conflict() {
    let steady = Steady::new("");
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "fetch_base");
    steady.expect("[worktree]\nfetch_base = false\n");
    steady.expect("[worktree]\nfetch_base = false\ncleanup = false\n");
    driver.key(KeyCode::Enter);
    // Written, but the text hasn't come yet.
    take_answers(&mut driver, 1);
    driver.key(KeyCode::Char('j'));
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 3);
    assert_eq!(steady.file.lock().unwrap().revision, 2);
    assert_hides(&driver, "has changed");
    go_to(&mut driver, "cleanup ");
    assert!(line(&driver, "cleanup ").contains("off · Environment"));
}

#[test]
fn harness_profiles_are_added_renamed_edited_and_removed() {
    let steady = Steady::new(FULL);
    let mut driver = start(&steady, "profiles");
    assert_shows(&driver, "claude · Claude Code 2.1.354");
    assert_shows(&driver, "gemini · Gemini CLI, not found");
    assert_shows(&driver, "odd · Stead knows no Harness nobody");

    driver.key(KeyCode::Char('a'));
    typed(&mut driver, "home");
    driver.key(KeyCode::Tab);
    driver.key(KeyCode::Right);
    assert_app_snapshots!(driver, "add_profile");
    steady.expect(&format!("{FULL}\n[profiles.home]\nharness = 'gemini'\n"));
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    let added = SettingsEdit::AddProfile {
        slug: "home".to_owned(),
    };
    let harness = set(for_profile("home"), &["harness"], json!("gemini"));
    assert_eq!(steady.edits()[0], [added, harness]);
    // It is selected, and its settings show.
    assert_shows(&driver, "› ▾ home · Gemini CLI, checking…");

    driver.key(KeyCode::Char('r'));
    assert_shows(&driver, "Rename the profile home");
    typed(&mut driver, "2");
    steady.expect(&format!("{FULL}\n[profiles.home2]\nharness = 'gemini'\n"));
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    let renamed = SettingsEdit::RenameProfile {
        from: "home".to_owned(),
        to: "home2".to_owned(),
    };
    assert_eq!(steady.edits()[1], [renamed]);
    assert_shows(&driver, "› ▾ home2");

    go_to(&mut driver, "enabled");
    steady.expect(&format!(
        "{FULL}\n[profiles.home2]\nharness = 'gemini'\nenabled = false\n"
    ));
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    let disabled = set(for_profile("home2"), &["enabled"], json!(false));
    assert_eq!(steady.edits()[2], [disabled]);
    assert!(line(&driver, "▾ home2").contains("· off"));

    // Removing asks first.
    for _ in 0..10 {
        driver.key(KeyCode::Char('k'));
        if driver.screen().contains("› ▾ home2") {
            break;
        }
    }
    driver.key(KeyCode::Char('x'));
    assert_shows(&driver, "Remove the profile home2?");
    assert_app_snapshots!(driver, "remove_profile");
    assert_eq!(steady.edits().len(), 3);
    steady.expect(FULL);
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    let removed = SettingsEdit::RemoveProfile {
        slug: "home2".to_owned(),
    };
    assert_eq!(steady.edits()[3], [removed]);
    assert_hides(&driver, "home2");
}

#[test]
fn a_profile_that_stead_comes_with_is_neither_renamed_nor_removed() {
    let steady = Steady::new("");
    let mut driver = start(&steady, "profiles");
    for key in ['r', 'x'] {
        driver.key(KeyCode::Char(key));
        assert_shows(&driver, "claude comes with Stead, so it stays");
    }
    // Setting something puts it in the file.
    driver.key(KeyCode::Enter);
    go_to(&mut driver, "home ");
    driver.key(KeyCode::Enter);
    typed(&mut driver, "/work/claude");
    steady.expect("[profiles.claude]\nhome = '/work/claude'\n");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    let expected = set(for_profile("claude"), &["home"], json!("/work/claude"));
    assert_eq!(steady.edits(), [[expected]]);
}

#[test]
fn a_profiles_variable_can_be_kept_in_the_file_or_as_a_secret() {
    let steady = Steady::new(FULL);
    let mut driver = start(&steady, "profiles");
    go_to(&mut driver, "work ·");
    driver.key(KeyCode::Enter);
    go_to(&mut driver, "env.REGION");
    assert!(line(&driver, "env.REGION").contains("eu · Environment"));
    assert!(line(&driver, "env.API_KEY").contains("••••••"));
    driver.key(KeyCode::Enter);
    // It is in the file, so it shows.
    assert_shows(&driver, "› eu");
    typed(&mut driver, "1");
    steady.expect(FULL);
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    let expected = set(for_profile("work"), &["env", "REGION"], json!("eu1"));
    assert_eq!(steady.edits(), [[expected]]);
}

#[test]
fn signing_in_covers_the_screen_and_then_the_harnesses_are_looked_at_again() {
    let steady = Steady::new("");
    let terminal = TerminalId::new("01KCRT0000TERM000000000001");
    let started = terminal.clone();
    steady.fake.respond(
        RequestBody::ProfileSignIn {
            profile: "claude".to_owned(),
        },
        Outcome::Result(ResponseBody::ProfileSignInStarted {
            terminal_id: started,
        }),
    );
    let mut driver = start(&steady, "profiles");
    let lists = |body: &RequestBody| matches!(body, RequestBody::HarnessList);
    assert_eq!(steady.count(lists), 1);
    driver.key(KeyCode::Char('s'));
    driver.wait_for(is_answer);
    assert_shows(&driver, "Sign in: claude");
    assert_app_snapshots!(driver, "sign_in");

    // `prefix x` ends it.
    steady.harnesses.lock().unwrap()[0]["name"] = json!("Claude Code, signed in");
    driver.key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
    driver.key(KeyCode::Char('x'));
    assert_shows(&driver, "claude · Claude Code 2.1.354");
    assert_eq!(steady.count(lists), 1, "Steady gets a moment");
    driver.tick_at(1_500);
    steady
        .fake
        .wait_for_request(|body| matches!(body, RequestBody::HarnessList));
    while !driver.screen().contains("signed in") {
        driver.wait_for(is_answer);
    }
    assert_eq!(steady.count(lists), 2);
}

#[test]
fn a_sign_in_that_steady_refuses_says_why() {
    let steady = Steady::new("");
    steady.fake.respond_with(|body, _| {
        let is_it = matches!(body, RequestBody::ProfileSignIn { .. });
        is_it.then(|| {
            Outcome::Error(RequestError {
                code: ErrorCode::SignInUnsupported,
                message: "business accounts sign in elsewhere".to_owned(),
                details: None,
            })
        })
    });
    let mut driver = start(&steady, "profiles");
    driver.key(KeyCode::Char('s'));
    driver.wait_for(is_answer);
    assert_shows(&driver, "business accounts sign in elsewhere");
    // Nothing is asked where Stead can't sign in at all.
    go_to(&mut driver, "gemini ·");
    assert_hides(&driver, "sign in ·");
    driver.key(KeyCode::Char('s'));
    assert_shows(&driver, "can't sign in to the Harness of gemini");
    let sign_ins = |body: &RequestBody| matches!(body, RequestBody::ProfileSignIn { .. });
    assert_eq!(steady.count(sign_ins), 1);
}

#[test]
fn steads_instructions_show_beside_their_toggle() {
    let steady = Steady::new("");
    let mut driver = start(&steady, "profiles");
    driver.key(KeyCode::Enter);
    go_to(&mut driver, "instructions.stead");
    assert!(line(&driver, "instructions.stead").contains("on · default"));
    assert_shows(&driver, "Stead sends:");
    assert_shows(&driver, "You are running in Stead.");
    assert_app_snapshots!(driver, "instructions");
    steady.expect("[profiles.claude]\ninstructions.stead = false\n");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    let expected = set(
        for_profile("claude"),
        &["instructions", "stead"],
        json!(false),
    );
    assert_eq!(steady.edits(), [[expected]]);
    assert_shows(&driver, "Nothing is sent.");
    assert_hides(&driver, "You are running in Stead.");
}

#[test]
fn a_form_keeps_its_input_when_steadys_file_has_changed() {
    let steady = Steady::new("[archive]\nafter_days = 3\n");
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "after_days");
    driver.key(KeyCode::Enter);
    typed(&mut driver, "0");
    steady.write("[archive]\nafter_days = 5\n");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    assert_shows(&driver, "› 30");
    assert_shows(
        &driver,
        "steady.toml has changed since you opened this. It says 5 now.",
    );
    assert_app_snapshots!(driver, "conflict");

    // Saved again, it is for the version that shows now.
    steady.expect("[archive]\nafter_days = 30\n");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    assert_eq!(steady.edits().len(), 2);
    assert_eq!(steady.file.lock().unwrap().revision, 2);
    assert_hides(&driver, "has changed");
    assert!(line(&driver, "after_days").contains("30 · Environment"));
}

#[test]
fn a_toggle_is_not_repeated_when_the_file_has_changed() {
    let steady = Steady::new("[worktree]\ncleanup = true\n");
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "cleanup ");
    steady.write("[worktree]\ncleanup = false\n");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    assert_shows(&driver, "steady.toml has changed, so nothing was written");
    assert!(line(&driver, "cleanup ").contains("off · Environment"));
    assert_eq!(steady.edits().len(), 1);
}

#[test]
fn a_form_keeps_its_input_when_this_devices_file_has_changed() {
    let steady = Steady::new("");
    let mut driver = start_with(&steady, "conversation", CONFIG);
    go_to(&mut driver, "output_lines");
    driver.key(KeyCode::Enter);
    typed(&mut driver, "0");
    let changed = CONFIG.replace("output_lines = 8", "output_lines = 2");
    driver.write_config_unnoticed(&changed);
    driver.key(KeyCode::Enter);
    assert_eq!(driver.saved_config(), changed, "nothing is written");
    assert_shows(&driver, "› 80");
    assert_shows(
        &driver,
        "config.toml has changed since you opened this. It says 2 now.",
    );
    driver.key(KeyCode::Enter);
    assert_eq!(
        driver.saved_config(),
        CONFIG.replace("output_lines = 8", "output_lines = 80")
    );
}

#[test]
fn what_a_file_would_be_refused_for_shows_in_the_form() {
    let steady = Steady::new("");
    let mut driver = start(&steady, "keys");
    go_to(&mut driver, "prefix");
    driver.key(KeyCode::Enter);
    typed(&mut driver, "g");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "`g` could no longer be typed");
    assert_shows(&driver, "› g");

    steady.fake.respond_with(|_, _| None);
    let steady = Steady::new("");
    let mut driver = start(&steady, "environment");
    steady.file.lock().unwrap().next.clear();
    go_to(&mut driver, "clone_dir");
    driver.key(KeyCode::Enter);
    driver.client_event(ClientEvent::Disconnected);
    typed(&mut driver, "/work");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Steady can't be reached");
    assert_shows(&driver, "› /work");
    assert_eq!(steady.edits(), [] as [Vec<SettingsEdit>; 0]);
}

#[test]
fn the_view_follows_steadys_file() {
    let steady = Steady::new("[archive]\nafter_days = 3\n");
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "after_days");
    let texts = |body: &RequestBody| matches!(body, RequestBody::SettingsText);
    assert_eq!(steady.count(texts), 1);

    // One good version replaces another, which nothing announces.
    steady.write("[archive]\nafter_days = 9\n");
    driver.tick_at(1_000);
    driver.tick_at(2_500);
    driver.wait_for(is_answer);
    assert_eq!(steady.count(texts), 2);
    assert!(line(&driver, "after_days").contains("9 · Environment"));
    assert_app_snapshots!(driver, "reloaded");

    // A bad one is announced at once, and the settings from before stay in force.
    steady.write("[archive\n");
    let status = json!({
        "file": "/home/me/.config/stead/steady.toml",
        "line": 1,
        "message": "invalid table header",
    });
    steady
        .fake
        .upsert_index_record("settings_status", "steady.toml", status);
    driver.wait_for(is_change);
    driver.wait_for(is_answer);
    assert_shows(
        &driver,
        "steady.toml is refused: line 1: invalid table header",
    );
    assert!(line(&driver, "after_days").contains("9 · Environment"));
    for _ in 0..40 {
        driver.key(KeyCode::Char('k'));
    }
    assert_shows(&driver, "▾ steady.toml is refused");
    assert_shows(&driver, "◆ line 1: invalid table header");
    assert_app_snapshots!(driver, "refused");
    steady.write("[archive]\nafter_days = 11\n");
    steady
        .fake
        .delete_index_record("settings_status", "steady.toml");
    driver.wait_for(is_change);
    driver.wait_for(is_answer);
    assert_hides(&driver, "is refused");
    go_to(&mut driver, "after_days");
    assert!(line(&driver, "after_days").contains("11 · Environment"));
}

#[test]
fn steadys_file_is_only_asked_for_while_it_shows() {
    let steady = Steady::new("");
    let mut driver = start(&steady, "environment");
    let texts = |body: &RequestBody| matches!(body, RequestBody::SettingsText);
    driver.key(KeyCode::BackTab);
    for second in 1..10 {
        driver.tick_at(second * 1_000);
    }
    click_on(&mut driver, "◆ Needs you");
    for second in 10..20 {
        driver.tick_at(second * 1_000);
    }
    assert_eq!(steady.count(texts), 1);
}

#[test]
fn the_view_follows_this_devices_file() {
    let steady = Steady::new("");
    let mut driver = start_with(&steady, "conversation", CONFIG);
    driver.save_config("[conversation]\ntools = 'list'\n");
    assert!(line(&driver, "tools ").contains("list · config.toml"));
    assert!(line(&driver, "thinking ").contains("collapse · default"));
    // What a refused version says shows too, since an edit is made to that.
    driver.save_config("[conversation]\ntools = 'none'\n");
    assert_shows(&driver, "config.toml is refused");
    assert!(line(&driver, "tools ").contains("none · config.toml"));
    assert!(line(&driver, "thinking ").contains("collapse · default"));
    // Of one that isn't TOML, there is nothing to show.
    driver.save_config("[conversation\n");
    assert!(line(&driver, "tools ").contains("none · config.toml"));
}

#[test]
fn a_steady_without_these_requests_says_so() {
    let fake = FakeSteady::new();
    let project = json!({ "path": REPOSITORY, "title": "stead" });
    fake.upsert_index_record("project", "stead", project);
    let tui = SteadTui::new("/tmp");
    let mut driver = AppDriver::new(tui, fake.client());
    driver.tick();
    driver.wait_for(is_index);
    click_on(&mut driver, "⚙ Settings");
    take_answers(&mut driver, 2);
    assert_shows(&driver, "Steady's settings can't be shown:");
    let asked = fake.requests().len();
    driver.tick_at(10_000);
    assert_eq!(
        fake.requests().len(),
        asked,
        "it isn't asked again and again"
    );
}

#[test]
fn a_preset_writes_the_six_settings_it_covers_at_once() {
    let steady = Steady::new("");
    let mut driver = start_with(&steady, "conversation", CONFIG);
    assert!(line(&driver, "preset").contains("custom"));
    driver.key(KeyCode::Enter);
    assert_hides(&driver, "(•)");
    assert_app_snapshots!(driver, "presets");
    for _ in 0..3 {
        driver.key(KeyCode::Down);
    }
    driver.key(KeyCode::Enter);
    assert!(line(&driver, "preset").contains("zen"));
    let written = "\
[conversation]
thinking = \"hide\" # all of it
output_lines = 8
tools = \"hide\"
output = \"hide\"
subagents = \"hide\"
messages = \"hide\"
finished = \"fold\"
";
    let saved = driver.saved_config();
    assert!(saved.contains(written), "{saved}");
    assert!(!saved.contains("preset"), "{saved}");

    for (at, name) in ["default", "panel", "full", "zen"].into_iter().enumerate() {
        driver.key(KeyCode::Enter);
        for _ in 0..4 {
            driver.key(KeyCode::Up);
        }
        for _ in 0..at {
            driver.key(KeyCode::Down);
        }
        driver.key(KeyCode::Enter);
        assert!(line(&driver, "preset").contains(name), "{name}");
    }
}

#[test]
fn keys_and_commands_are_added_changed_and_removed() {
    let steady = Steady::new("");
    let mut driver = start_with(&steady, "keys", CONFIG);
    go_to(&mut driver, "sidebar ");
    driver.key(KeyCode::Enter);
    typed(&mut driver, "g g");
    driver.key(KeyCode::Tab);
    typed(&mut driver, "select_f");
    assert_shows(&driver, "select_first");
    assert_app_snapshots!(driver, "add_key");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "isn't one of the choices");
    typed(&mut driver, "irst");
    driver.key(KeyCode::Enter);
    let saved = driver.saved_config();
    let expected = "[keys.sidebar]\nn = 'new_thread'\n\"g g\" = \"select_first\"\n";
    assert!(saved.contains(expected), "{saved}");
    go_to(&mut driver, "sidebar.n");
    driver.key(KeyCode::Char('x'));
    assert_hides(&driver, "sidebar.n ");

    go_to(&mut driver, "command[1]");
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Tab);
    typed(&mut driver, " -p .");
    driver.key(KeyCode::Tab);
    driver.key(KeyCode::Right);
    driver.key(KeyCode::Right);
    assert_shows(&driver, "› ‹ tab ›");
    driver.key(KeyCode::Enter);
    let saved = driver.saved_config();
    let expected =
        "[[keys.command]]\nkey = 'prefix g'\ncommand = \"lazygit -p .\"\nrun = \"tab\"\n";
    assert!(saved.contains(expected), "{saved}");
    driver.key(KeyCode::Char('x'));
    assert!(!driver.saved_config().contains("keys.command"));
}

#[test]
fn the_conversations_settings_open_over_it() {
    let steady = FakeSteady::new();
    let thread = json!({
        "cwd": REPOSITORY,
        "title": "Cut the first release",
        "profile": "claude",
        "harness": "claude",
        "state": "idle",
        "project_id": "stead",
        "updated_at": "2026-12-24T10:00:00.000Z",
    });
    let project = json!({ "path": REPOSITORY, "title": "stead" });
    steady.upsert_index_record("project", "stead", project);
    steady.upsert_index_record("thread", THREAD, thread);
    let mut log = Log::new(&steady);
    let thought = create(
        "think",
        json!({ "type": "reasoning", "text": "Tags come last." }),
    );
    log.append([
        user("ask", "Release it"),
        set_turn("ask"),
        started(),
        thought,
        text("said", "assistant_message", "Looking at the tags."),
        text("done", "assistant_message", "It is out."),
        completed("end"),
    ]);
    let mut driver = AppDriver::new(SteadTui::new(REPOSITORY), steady.client());
    driver.tick();
    driver.wait_for(is_snapshot);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    assert_hides(&driver, "Looking at the tags.");

    driver.key(KeyCode::Char(' '));
    driver.key(KeyCode::Char('a'));
    assert_shows(&driver, "preset");
    assert_app_snapshots!(driver, "over_conversation");
    // `full` folds nothing, which shows as soon as it is chosen.
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Down);
    driver.key(KeyCode::Down);
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "full");
    assert_shows(&driver, "Looking at the tags.");
    assert_shows(&driver, "Tags come last.");
    assert!(driver.saved_config().contains("finished = \"open\""));
    driver.key(KeyCode::Char('j'));
    assert_shows(&driver, "x clear");
    driver.key(KeyCode::Char('x'));
    assert!(!driver.saved_config().contains("thinking"));
    // The keys are the Settings View's, so what the hint says is what works.
    let saved = driver.saved_config();
    let keys = "[keys.page.settings]\nx = 'none'\nd = 'clear_setting'\n";
    driver.save_config(&format!("{saved}{keys}"));
    driver.key(KeyCode::Char('j'));
    assert_shows(&driver, "d clear");
    driver.key(KeyCode::Char('x'));
    assert!(driver.saved_config().contains("tools"));
    driver.key(KeyCode::Char('d'));
    assert!(!driver.saved_config().contains("tools"));
    driver.key(KeyCode::Esc);
    assert_hides(&driver, "preset");
    assert_shows(&driver, "Looking at the tags.");
}

/// Lets a second and a half pass, which is as long as Steady gets to take over a change, and feeds
/// the driver the Harnesses.
fn take_harnesses(steady: &Steady, driver: &mut Driver, millis: i64) {
    let lists = |body: &RequestBody| matches!(body, RequestBody::HarnessList);
    let before = steady.count(lists);
    driver.tick_at(millis);
    let asked = common::wait_for(|| (steady.count(lists) > before).then_some(()));
    asked.expect("the Harnesses are asked for");
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::HarnessList { .. }),
                ..
            }
        )
    });
}

#[test]
fn the_profiles_follow_a_file_that_something_else_writes() {
    let steady = Steady::new("");
    let mut driver = start(&steady, "profiles");
    let lists = |body: &RequestBody| matches!(body, RequestBody::HarnessList);

    // A profile is added, and Steady lists it with its binary.
    steady.write("[profiles.home]\nharness = 'gemini'\n");
    driver.tick_at(2_500);
    driver.wait_for(is_answer);
    assert_shows(&driver, "home · Gemini CLI, checking…");
    assert_eq!(steady.count(lists), 1, "Steady gets a moment");
    let home = json!({
        "slug": "home",
        "configured": true,
        "enabled": true,
        "binary": { "type": "found", "path": "/opt/gemini", "version": "0.9", "tested": false },
    });
    let push = |to: &Value| {
        let mut all = steady.harnesses.lock().unwrap();
        all[1]["profiles"].as_array_mut().unwrap().push(to.clone());
    };
    push(&home);
    take_harnesses(&steady, &mut driver, 4_000);
    assert_shows(&driver, "home · Gemini CLI 0.9");

    // One takes the place of the profile that Stead comes with, and leaves it again.
    steady.harnesses.lock().unwrap()[1]["profiles"][0]["configured"] = json!(true);
    steady.write("[profiles.gemini]\nname = 'Mine'\n");
    driver.tick_at(6_500);
    driver.wait_for(is_answer);
    take_harnesses(&steady, &mut driver, 8_000);
    assert_shows(&driver, "gemini ·");
    steady.harnesses.lock().unwrap()[1]["profiles"][0]["configured"] = json!(false);
    steady.write("");
    driver.tick_at(10_500);
    driver.wait_for(is_answer);
    take_harnesses(&steady, &mut driver, 12_000);
    assert_shows(&driver, "gemini ·");

    // Nothing else has the Harnesses asked for.
    let before = steady.count(lists);
    steady.write("[archive]\nafter_days = 3\n");
    driver.tick_at(14_500);
    driver.wait_for(is_answer);
    driver.tick_at(16_000);
    assert_eq!(steady.count(lists), before);
}

#[test]
fn a_conflict_on_an_override_says_what_the_project_has_now() {
    let steady = Steady::new("[archive]\nafter_days = 3\n");
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "after_days");
    driver.key(KeyCode::Char('o'));
    typed(&mut driver, "0");
    steady.write("[archive]\nafter_days = 3\n[projects.'/work/stead'.archive]\nafter_days = 5\n");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    assert_shows(&driver, "has changed since you opened this. It says 5 now.");
    // And when it goes again meanwhile.
    steady.write("[archive]\nafter_days = 3\n");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    assert_shows(&driver, "It doesn't set this now.");
}

#[test]
fn a_conflict_on_a_credential_does_not_show_it() {
    let steady = Steady::new("[profiles.agy]\nname = 'Mine'\n");
    let mut driver = start(&steady, "profiles");
    go_to(&mut driver, "agy ·");
    driver.key(KeyCode::Enter);
    go_to(&mut driver, "api_key");
    driver.key(KeyCode::Enter);
    typed(&mut driver, "hunter2");
    steady.write("[profiles.agy]\nname = 'Mine'\napi_key = 'sk-123'\n");
    driver.key(KeyCode::Enter);
    // The secret under a name that is new, the edit, and the text.
    take_answers(&mut driver, 3);
    assert_shows(&driver, "It says •••••• now.");
    assert_hides(&driver, "sk-123");
}

#[test]
fn a_conflict_on_a_webhook_says_that_there_is_one_now() {
    let steady = Steady::new("");
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "webhook");
    driver.key(KeyCode::Enter);
    typed(&mut driver, "https://ntfy.sh/me");
    steady.write("[notifications.webhook]\nurl = 'https://example.com'\n");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    assert_shows(
        &driver,
        "has changed since you opened this. It is there now.",
    );
}

#[test]
fn a_file_that_cannot_be_read_for_a_moment_is_followed_again() {
    let steady = Steady::new("[archive]\nafter_days = 3\n");
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "after_days");
    let texts = |body: &RequestBody| matches!(body, RequestBody::SettingsText);

    let why = "steady.toml can't be read: invalid utf-8";
    steady.file.lock().unwrap().unreadable = Some(why.to_owned());
    let status = json!({ "file": "steady.toml", "message": "it isn't text" });
    let fake = &steady.fake;
    fake.upsert_index_record("settings_status", "steady.toml", status);
    driver.wait_for(is_change);
    driver.wait_for(is_answer);
    assert_shows(&driver, why);
    assert!(line(&driver, "after_days").contains("3 · Environment"));
    for _ in 0..40 {
        driver.key(KeyCode::Char('k'));
    }
    assert_shows(&driver, "▾ steady.toml can't be read");
    assert_app_snapshots!(driver, "unreadable");

    // It is asked for again by itself, but no more often than otherwise.
    let before = steady.count(texts);
    driver.tick_at(1_000);
    assert_eq!(steady.count(texts), before);
    driver.tick_at(2_500);
    driver.wait_for(is_answer);
    assert_eq!(steady.count(texts), before + 1);

    // Mended, it shows at once.
    steady.file.lock().unwrap().unreadable = None;
    steady.write("[archive]\nafter_days = 9\n");
    fake.delete_index_record("settings_status", "steady.toml");
    driver.wait_for(is_change);
    driver.wait_for(is_answer);
    assert_hides(&driver, "can't be read");
    go_to(&mut driver, "after_days");
    assert!(line(&driver, "after_days").contains("9 · Environment"));
}

#[test]
fn a_form_with_a_conflict_waits_for_a_file_that_cannot_be_read() {
    let steady = Steady::new("[archive]\nafter_days = 3\n");
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "after_days");
    driver.key(KeyCode::Enter);
    typed(&mut driver, "0");
    steady.write("[archive]\nafter_days = 5\n");
    steady.file.lock().unwrap().unreadable = Some("no permission".to_owned());
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    assert_shows(&driver, "it can't be read: no permission");
    assert_shows(&driver, "› 30");
    steady.file.lock().unwrap().unreadable = None;
    driver.tick_at(2_500);
    driver.wait_for(is_answer);
    assert_shows(&driver, "It says 5 now.");
    steady.expect("[archive]\nafter_days = 30\n");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    assert!(line(&driver, "after_days").contains("30 · Environment"));
}

#[test]
fn a_list_in_a_refused_file_keeps_what_was_just_added() {
    let steady = Steady::new("");
    let good = "[[keys.command]]\nkey = 'prefix g'\ncommand = 'lazygit'\n";
    let mut driver = start_with(&steady, "keys", good);
    // The second one isn't finished, so the file is refused.
    let broken = format!("{good}\n# Mine\n[[keys.command]]\nkey = 'prefix y'\ncommand = ''\n");
    driver.save_config(&broken);
    go_to(&mut driver, "command[1]");
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Tab);
    typed(&mut driver, " -p .");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "its command is empty");
    assert_eq!(driver.saved_config(), broken);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('x'));
    assert_shows(&driver, "its command is empty");
    assert_eq!(driver.saved_config(), broken);

    // It has a row of its own, where it can be mended.
    go_to(&mut driver, "command[2]");
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Tab);
    typed(&mut driver, "htop");
    driver.key(KeyCode::Enter);
    assert_eq!(driver.saved_config(), broken.replace("''", "\"htop\""));
    assert_hides(&driver, "is refused");
}

#[test]
fn a_list_is_not_built_again_from_before_the_last_edit() {
    let steady = Steady::new("");
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "roots");
    driver.key(KeyCode::Enter);
    typed(&mut driver, "/work");
    let one = "[[projects.roots]]\npath = '/work'\n";
    steady.expect(one);
    driver.key(KeyCode::Enter);
    // Written, but the text hasn't come yet.
    take_answers(&mut driver, 1);
    driver.key(KeyCode::Enter);
    typed(&mut driver, "/play");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "› /play");
    assert_eq!(steady.edits().len(), 1);
    take_answers(&mut driver, 1);
    steady.expect("");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    let roots = json!([{ "path": "/work" }, { "path": "/play" }]);
    let expected = set(SettingsScope::Environment, &["projects", "roots"], roots);
    assert_eq!(steady.edits()[1], [expected]);
}

#[test]
fn a_boolean_whose_value_is_not_known_is_chosen() {
    let steady = Steady::new("");
    let mut driver = start(&steady, "environment");
    // Whether it is on by default depends on the machine that Steady is on.
    go_to(&mut driver, "keep_awake");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "( ) on");
    driver.key(KeyCode::Down);
    steady.expect("keep_awake = false\n");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    let expected = set(SettingsScope::Environment, &["keep_awake"], json!(false));
    assert_eq!(steady.edits(), [[expected]]);
}

#[test]
fn an_old_name_beside_something_that_is_no_table_still_shows() {
    // Steady refuses each of these. They have to be mended in an editor, since no row has a value
    // that is where a table belongs, but the View has to say what is wrong.
    let environment = "archive = false\n[settle]\nafter_days = 3\n";
    let project = "[projects.'/work/stead']\narchive = false\nsettle.after_days = 3\n";
    for text in [environment, project] {
        let steady = Steady::new(text);
        let status = json!({ "file": "steady.toml", "message": "`archive` has to be a table" });
        steady
            .fake
            .upsert_index_record("settings_status", "steady.toml", status);
        for tab in ["environment", "project", "profiles"] {
            let driver = start(&steady, tab);
            assert_shows(&driver, "`archive` has to be a table");
        }
        let mut driver = start(&steady, "environment");
        go_to(&mut driver, "after_days");
        assert!(line(&driver, "after_days").contains("default"));
        steady.write("[settle]\nafter_days = 3\n");
        steady
            .fake
            .delete_index_record("settings_status", "steady.toml");
        driver.wait_for(is_change);
        driver.wait_for(is_answer);
        assert!(line(&driver, "after_days").contains("3 · Environment"));
    }
}

#[test]
fn a_conflict_with_a_file_that_is_not_toml_names_no_value() {
    let steady = Steady::new("[archive]\nafter_days = 3\n");
    let mut driver = start(&steady, "environment");
    go_to(&mut driver, "after_days");
    driver.key(KeyCode::Enter);
    typed(&mut driver, "0");
    steady.write("[archive]\nafter_days = 5\n[worktree\n");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    assert_shows(&driver, "Mend it, then save again.");
    assert_hides(&driver, "It says");
    assert_shows(&driver, "› 30");
    // Mended, it says what is there before anything is written over it.
    steady.write("[archive]\nafter_days = 5\n");
    driver.key(KeyCode::Enter);
    take_answers(&mut driver, 2);
    assert_shows(&driver, "It says 5 now.");

    let mut driver = start_with(&steady, "conversation", CONFIG);
    go_to(&mut driver, "output_lines");
    driver.key(KeyCode::Enter);
    typed(&mut driver, "0");
    let changed = CONFIG.replace("output_lines = 8", "output_lines = 2") + "[tabs\n";
    driver.write_config_unnoticed(&changed);
    driver.key(KeyCode::Enter);
    assert_eq!(driver.saved_config(), changed, "nothing is written");
    assert_shows(&driver, "Mend it, then save again.");
    assert_hides(&driver, "It says");
    assert_shows(&driver, "› 80");
}

#[test]
fn a_file_that_is_not_toml_from_the_start_shows_no_defaults() {
    let broken = format!("{FULL}[worktree\n");
    let refuse = |steady: &Steady| {
        steady.write(&broken);
        let status = json!({ "file": "steady.toml", "message": "invalid table header" });
        let fake = &steady.fake;
        fake.upsert_index_record("settings_status", "steady.toml", status);
    };
    let mend = |steady: &Steady, driver: &mut Driver| {
        steady.write(FULL);
        let fake = &steady.fake;
        fake.delete_index_record("settings_status", "steady.toml");
        driver.wait_for(is_change);
        driver.wait_for(is_answer);
        assert_hides(driver, "is refused");
    };
    for (tab, name, value) in [
        ("environment", "after_days", "3 · Environment"),
        ("project", "setup_command", "bun install · Project"),
    ] {
        let steady = Steady::new("");
        refuse(&steady);
        let mut driver = start(&steady, tab);
        assert_shows(&driver, "▾ steady.toml is refused");
        assert_shows(&driver, "◆ invalid table header");
        assert_hides(&driver, "· default");
        assert_hides(&driver, name);
        driver.key(KeyCode::Char('j'));
        assert_shows(&driver, "It isn't valid TOML");
        mend(&steady, &mut driver);
        go_to(&mut driver, name);
        assert!(line(&driver, name).contains(value));
    }

    // Without the record, which may come after the text, it says so too.
    let driver = start(&Steady::new(&broken), "environment");
    assert_shows(&driver, "steady.toml is refused. It isn't valid TOML");

    // Steady still says which profiles there are, and signs in to them.
    let steady = Steady::new("");
    refuse(&steady);
    steady.harnesses.lock().unwrap()[0]["profiles"][1]["enabled"] = json!(false);
    let mut driver = start(&steady, "profiles");
    assert_shows(&driver, "◆ invalid table header");
    assert_shows(&driver, "gemini · Gemini CLI, not found");
    go_to(&mut driver, "work · Claude Code 2.1.354 · off");
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Char('j'));
    assert_shows(&driver, "Its settings show once steady.toml is mended.");
    assert_hides(&driver, "Stead comes with this profile");
    assert_shows(&driver, "Sign in…");
    assert_hides(&driver, "· default");
    assert_app_snapshots!(driver, "not_toml_from_the_start");
    mend(&steady, &mut driver);
    go_to(&mut driver, "name ");
    assert!(line(&driver, "name ").contains("Work · Environment"));
}

#[test]
fn a_profile_that_only_steady_knows_of_stays_while_the_file_is_not_toml() {
    let steady = Steady::new("[profiles.odd]\nharness = 'nobody'\nname = 'Odd'\n");
    let mut driver = start(&steady, "profiles");
    assert_hides(&driver, "work ·");
    // Steady took over `work` before the file broke, and the View has seen neither.
    steady.write("[profiles.work]\nharness = 'claude'\n[worktree\n");
    driver.tick_at(2_500);
    driver.wait_for(is_answer);
    assert_shows(&driver, "odd ·");
    go_to(&mut driver, "work ·");
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Char('j'));
    assert_shows(&driver, "Its settings show once steady.toml is mended.");
    assert_hides(&driver, "· default");
}
