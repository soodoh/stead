//! Changes to `steady.toml`, and the secret store.
//!
//! The first half is text in, text out: what an edit leaves in the file, and which credentials
//! leave it. The second half has clients of a real Steady ask for the changes.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use common::{Home, outcome, wait_for};
use serde_json::{Value, json};
use stead_client::Client;
use stead_daemon::settings::secrets::{SecretStore, UnresolvedSecret};
use stead_daemon::settings::{RootExclusion, registry};
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::settings::{SecretText, SettingsEdit, SettingsRevision, SettingsScope};

fn names(key: &str) -> Vec<String> {
    key.split(' ').map(str::to_owned).collect()
}

/// Sets the Environment's setting `key`, whose names have spaces between them.
fn set(key: &str, value: Value) -> SettingsEdit {
    set_in(SettingsScope::Environment, key, value)
}

fn set_in(scope: SettingsScope, key: &str, value: Value) -> SettingsEdit {
    let key = names(key);
    SettingsEdit::Set { scope, key, value }
}

fn clear(key: &str) -> SettingsEdit {
    clear_in(SettingsScope::Environment, key)
}

fn clear_in(scope: SettingsScope, key: &str) -> SettingsEdit {
    let key = names(key);
    SettingsEdit::Clear { scope, key }
}

fn project(repo_path: &str) -> SettingsScope {
    SettingsScope::Project {
        repo_path: repo_path.to_owned(),
    }
}

fn profile(slug: &str) -> SettingsScope {
    SettingsScope::Profile {
        slug: slug.to_owned(),
    }
}

fn add_profile(slug: &str) -> SettingsEdit {
    SettingsEdit::AddProfile {
        slug: slug.to_owned(),
    }
}

fn rename_profile(from: &str, to: &str) -> SettingsEdit {
    SettingsEdit::RenameProfile {
        from: from.to_owned(),
        to: to.to_owned(),
    }
}

fn remove_profile(slug: &str) -> SettingsEdit {
    SettingsEdit::RemoveProfile {
        slug: slug.to_owned(),
    }
}

/// `text` with `edits` made to it, which has to be a good file.
#[track_caller]
fn edited(text: &str, edits: &[SettingsEdit]) -> String {
    let new = registry()
        .edit(text, edits)
        .unwrap_or_else(|error| panic!("{error:?}\n{text}"));
    if let Err(error) = registry().load(&new, &Default::default()) {
        panic!("{error}\n{new}");
    }
    new
}

#[test]
fn an_edit_changes_its_settings_and_nothing_else() {
    let text = r#"# My settings.

log.level = 'debug' # for now
# Worktrees
worktree.cleanup = true
# Log more
archive.after_days = 3   # days
worktree.branch_prefix = "me"

[threads] # new ones
# Not the checkout.
default_workspace = "worktree"
colour = "from a newer Steady"

[projects."/code/stead"]
archive.after_days = 30 # longer

# Work
[profiles.work]
color = "red"
"#;
    let edits = [
        set("worktree cleanup", json!(false)),
        set("archive after_days", json!(5)),
        clear("worktree branch_prefix"),
        set("threads follow_up", json!("queue")),
        set_in(project("/code/stead"), "archive after_days", json!(60)),
        set_in(
            project("/code/other"),
            "worktree setup_command",
            json!("make"),
        ),
        set_in(profile("work"), "args", json!(["-v", "it's"])),
        set("environment name", json!("home")),
    ];
    let expected = r#"# My settings.

log.level = 'debug' # for now
# Worktrees
worktree.cleanup = false
# Log more
archive.after_days = 5   # days

[threads] # new ones
# Not the checkout.
default_workspace = "worktree"
colour = "from a newer Steady"
follow_up = "queue"

[projects."/code/stead"]
archive.after_days = 60 # longer

# Work
[profiles.work]
color = "red"
args = ["-v", "it's"]

[projects."/code/other".worktree]
setup_command = "make"

[environment]
name = "home"
"#;
    assert_eq!(edited(text, &edits), expected);
}

#[test]
fn a_table_is_set_as_a_whole() {
    let model = json!({ "profile": "work", "options": { "fast": true, "effort": "high" } });
    let edits = [set("threads default_model", model)];
    assert_eq!(
        edited("", &edits),
        "[threads]\ndefault_model = { profile = \"work\", options = { fast = true, effort = \
         \"high\" } }\n"
    );
}

#[test]
fn an_override_that_is_cleared_leaves_the_environments_setting() {
    let text = "[archive]\nafter_days = 3\n\n[projects.\"/a\".archive]\n# Why\nafter_days = 9\n";
    assert_eq!(
        edited(text, &[clear_in(project("/a"), "archive after_days")]),
        "[archive]\nafter_days = 3\n\n[projects.\"/a\".archive]\n# Why\n"
    );
    // Nothing to clear.
    let edits = [clear("archive on_pr_close"), clear("web allowed_origins")];
    assert_eq!(edited(text, &edits), text);
}

#[test]
fn a_setting_is_cleared_from_an_inline_table_with_its_own_comment() {
    let text =
        |lines: &str| format!("threads.default_model = {{\n  # Why\n{lines}  # the end\n}}\n");
    let profile = "  profile = \"a\", # about the profile\n";
    let model = "  model = \"m\", # about the model\n";
    let options = "  options = { fast = true, effort = \"high\" } # about them\n";
    let all = text(&format!("{profile}{model}{options}"));
    let clear = |key: &str| edited(&all, &[clear(&format!("threads default_model {key}"))]);
    assert_eq!(clear("model"), text(&format!("{profile}{options}")));
    assert_eq!(clear("options"), text(&format!("{profile}{model}")));
    assert_eq!(
        clear("options fast"),
        all.replace("{ fast = true, effort", "{ effort")
    );

    let model = "  , model = \"m\"\n";
    let options = "  , options = {}\n";
    let commas_first = text(&format!("  profile = \"a\"\n{model}{options}"));
    for (key, line) in [("model", model), ("options", options)] {
        let edits = [self::clear(&format!("threads default_model {key}"))];
        assert_eq!(
            edited(&commas_first, &edits),
            commas_first.replace(line, "")
        );
    }
}

#[test]
fn a_setting_cleared_from_an_inline_table_leaves_the_comments_of_the_others() {
    for (inside, key, left) in [
        // The brace, or another setting, is on its line.
        (
            "\n  profile = 'a', # keep\n  model = 'm' }",
            "model",
            "\n  profile = 'a' # keep\n }",
        ),
        (
            "\n  profile = 'a', # keep\n  model = 'm', options = {} # both\n}",
            "model",
            "\n  profile = 'a', # keep\n  options = {} # both\n}",
        ),
        (
            "\n  profile = 'a', model = 'm', # both\n  options = {}\n}",
            "model",
            "\n  profile = 'a', # both\n  options = {}\n}",
        ),
        // The commas come first.
        (
            "\n  profile = 'a' # keep\n  , model = 'm' # goes\n  , options = {} # stays\n}",
            "model",
            "\n  profile = 'a' # keep\n  , options = {} # stays\n}",
        ),
        (
            "\n  profile = 'a' # keep\n  , model = 'm' }",
            "model",
            "\n  profile = 'a' # keep\n   }",
        ),
        // It is the first one.
        (
            " # the table\n  model = 'm', profile = 'a' }",
            "model",
            " # the table\n  profile = 'a' }",
        ),
        (
            " # the table\n  model = 'm' # goes\n  , profile = 'a' # stays\n}",
            "model",
            " # the table\n # goes\n  profile = 'a' # stays\n}",
        ),
        // Its comma is behind the comment.
        (
            "\n  profile = 'a', # keep\n  model = 'm' # behind\n  , options = {}\n}",
            "model",
            "\n  profile = 'a' # keep\n # behind\n  , options = {}\n}",
        ),
        // On one line.
        (" profile = 'a', model = 'm' }", "model", " profile = 'a' }"),
        (
            " profile = 'a', model = 'm', }",
            "model",
            " profile = 'a', }",
        ),
        (" model = 'm', profile = 'a' }", "model", " profile = 'a' }"),
        (
            " profile = 'a', options.fast = true, model = 'm', options.effort = 'high' }",
            "options",
            " profile = 'a', model = 'm' }",
        ),
    ] {
        let table = |inside: &str| format!("threads.default_model = {{{inside} # the end\n");
        let edits = [clear(&format!("threads default_model {key}"))];
        assert_eq!(edited(&table(inside), &edits), table(left));
    }
}

#[test]
fn a_harness_profile_stays_when_its_last_setting_is_cleared() {
    assert_eq!(
        edited(
            "profiles.work.color = \"red\"\n",
            &[clear_in(profile("work"), "color")]
        ),
        "[profiles.work]\n"
    );
    assert_eq!(edited("", &[clear_in(profile("work"), "color")]), "");
}

#[test]
fn a_setting_is_cleared_under_its_old_name_too() {
    let text = "[settle]\nafter_days = 3\non_pr_close = false\n";
    assert_eq!(
        edited(text, &[clear("archive after_days")]),
        "[settle]\non_pr_close = false\n"
    );
    assert_eq!(edited(text, &[clear("archive")]), "[settle]\n");
    let text = "[projects.\"/a\"]\nsettle.after_days = 3\n";
    assert_eq!(
        edited(text, &[clear_in(project("/a"), "archive after_days")]),
        "[projects.\"/a\"]\n"
    );
}

#[test]
fn line_endings_and_the_byte_order_mark_stay() {
    let text = "\u{feff}# Mine.\r\n[log]\r\nlevel = \"info\"\r\n";
    let edits = [set("log level", json!("warn")), add_profile("work")];
    assert_eq!(
        edited(text, &edits),
        "\u{feff}# Mine.\r\n[log]\r\nlevel = \"warn\"\r\n\r\n[profiles.work]\r\n"
    );
}

#[test]
fn a_harness_profile_is_added_and_removed() {
    let text = "# Mine.\n[profiles.claude] # the usual\ncolor = \"red\"\n";
    let added = format!("{text}\n[profiles.\"my work\"]\n");
    assert_eq!(edited(text, &[add_profile("my work")]), added);
    let edits = [
        add_profile("my work"),
        set_in(profile("my work"), "harness", json!("claude")),
    ];
    let filled = format!("{added}harness = \"claude\"\n");
    assert_eq!(edited(text, &edits), filled);
    assert_eq!(
        edited(&filled, &[remove_profile("claude")]),
        "# Mine.\n\n[profiles.\"my work\"]\nharness = \"claude\"\n"
    );
    assert_eq!(edited("", &[add_profile("work")]), "[profiles.work]\n");

    // However the others are written.
    assert_eq!(
        edited(
            "profiles = { a = { color = \"red\" } }\n",
            &[add_profile("b")]
        ),
        "profiles = { a = { color = \"red\" }, b = {} }\n"
    );
    assert_eq!(
        edited("profiles.a.color = \"red\"\n", &[add_profile("b")]),
        "profiles.a.color = \"red\"\n\n[profiles.b]\n"
    );
}

#[test]
fn a_harness_profile_is_renamed_wherever_the_file_names_it() {
    let text = r#"text_generation = { profile = "old", model = "old" }
threads.default_model.profile = 'old' # mine

[projects."/a".text_generation]
profile = "old"

[projects."/b".text_generation]
profile = "other"

[profiles.old.env] # of old
A = "old"

[profiles.other]

[profiles . "old"] # here
# old
usage.account = "old"
harness = "pi"
"#;
    let expected = r#"text_generation = { profile = "my work", model = "old" }
threads.default_model.profile = "my work" # mine

[projects."/a".text_generation]
profile = "my work"

[projects."/b".text_generation]
profile = "other"

[profiles."my work".env] # of old
A = "old"

[profiles.other]

[profiles . "my work"] # here
# old
usage.account = "old"
harness = "pi"
"#;
    assert_eq!(edited(text, &[rename_profile("old", "my work")]), expected);

    // The slug said which Harness it runs.
    for (text, expected) in [
        (
            "profiles.old.color = \"red\"\nkeep_awake = true\nprofiles.old.args = []\n",
            "profiles.new.color = \"red\"\nkeep_awake = true\nprofiles.new.args = []\n\
             profiles.new.harness = \"old\"\n",
        ),
        (
            "profiles = { old = { color = \"red\" } }\n",
            "profiles = { new = { color = \"red\", harness = \"old\" } }\n",
        ),
        (
            "[profiles]\nold.color = \"red\"\nold.usage.account = \"a\"\n",
            "[profiles]\nnew.color = \"red\"\nnew.usage.account = \"a\"\n\
             new.harness = \"old\"\n",
        ),
    ] {
        assert_eq!(edited(text, &[rename_profile("old", "new")]), expected);
    }
}

#[test]
fn an_edit_that_cannot_be_made_is_refused() {
    let invalid = ErrorCode::InvalidSettingsEdit;
    let unknown_edit = serde_json::from_value(json!({ "type": "sort" })).unwrap();
    for (text, edit, code, message) in [
        (
            "worktree = 3",
            set("worktree cleanup", json!(true)),
            invalid,
            "`worktree` is a value, not a table",
        ),
        (
            "",
            set("log level", json!([null])),
            invalid,
            "TOML can't have the value for `log.level`",
        ),
        (
            "",
            SettingsEdit::Clear {
                scope: SettingsScope::Environment,
                key: Vec::new(),
            },
            invalid,
            "the key is empty",
        ),
        (
            "",
            clear_in(project("stead"), "archive"),
            invalid,
            "isn't absolute",
        ),
        (
            "",
            set_in(SettingsScope::Unsupported, "a", json!(1)),
            invalid,
            "doesn't know the scope",
        ),
        ("", unknown_edit, invalid, "doesn't know the kind"),
        ("", add_profile(" "), invalid, "is blank"),
        ("[profiles.a]", rename_profile("a", ""), invalid, "is blank"),
        (
            "profiles = 3",
            add_profile("a"),
            invalid,
            "`profiles` is a value",
        ),
        (
            "[profiles.a]",
            add_profile("a"),
            ErrorCode::ProfileExists,
            "`a`",
        ),
        (
            "[profiles.a]\n[profiles.b]",
            rename_profile("a", "b"),
            ErrorCode::ProfileExists,
            "`b`",
        ),
        (
            "[profiles.a]",
            rename_profile("b", "c"),
            ErrorCode::UnknownProfile,
            "`b`",
        ),
        ("", remove_profile("a"), ErrorCode::UnknownProfile, "`a`"),
        (
            "\n[log",
            clear("log"),
            ErrorCode::InvalidSettings,
            "line 2: ",
        ),
    ] {
        let error = registry().edit(text, &[edit]).unwrap_err();
        assert_eq!(error.code, code, "{text}\n{error:?}");
        assert!(error.message.contains(message), "{text}\n{error:?}");
    }
}

/// `text` once its credentials are in a store that has `stored`, and what goes in there.
fn moved(text: &str, stored: &[(&str, &str)]) -> (String, BTreeMap<String, String>) {
    let moved = registry()
        .extract_secrets(text, &secrets(stored))
        .unwrap_or_else(|| panic!("nothing moves:\n{text}"));
    registry()
        .load(&moved.text, &Default::default())
        .unwrap_or_else(|error| panic!("{error}\n{}", moved.text));
    (moved.text, moved.secrets)
}

fn secrets(secrets: &[(&str, &str)]) -> BTreeMap<String, String> {
    let owned = secrets.iter();
    owned
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

#[test]
fn a_credential_in_a_sensitive_setting_becomes_a_reference_and_nothing_else_changes() {
    let text = "\u{feff}# Mine.
[profiles.work]
# The key
api_key   = 'sk-1' # from the console
env = { TOKEN = \"stays\" }

[profiles.\"my home\"]
api_key = { env = \"KEY\" }

[usage.sources]
proxy = { url = \"https://a\", headers = { X-Tag = \"a\\\"b\", Empty = \"\" }, interval = \"1h\" }
other.url = \"https://b\"
other.headers.Authorization = \"\"\"
multi
line\"\"\"

[notifications.webhook]
url = \"https://user:pass@c\"

[notifications.webhook.headers]
Authorization = \"Bearer é\"
Known = { secret = \"known\" }
";
    let expected = "\u{feff}# Mine.
[profiles.work]
# The key
api_key   = { secret = \"profiles.work.api_key\" } # from the console
env = { TOKEN = \"stays\" }

[profiles.\"my home\"]
api_key = { env = \"KEY\" }

[usage.sources]
proxy = { url = \"https://a\", headers = { X-Tag = { secret = \"usage.sources.proxy.headers.X-Tag\" }, Empty = \"\" }, interval = \"1h\" }
other.url = \"https://b\"
other.headers.Authorization = { secret = \"usage.sources.other.headers.Authorization\" }

[notifications.webhook]
url = \"https://user:pass@c\"

[notifications.webhook.headers]
Authorization = { secret = \"notifications.webhook.headers.Authorization\" }
Known = { secret = \"known\" }
";
    let (new, stored) = moved(text, &[]);
    assert_eq!(new, expected);
    let expected = [
        ("profiles.work.api_key", "sk-1"),
        ("usage.sources.proxy.headers.X-Tag", "a\"b"),
        ("usage.sources.other.headers.Authorization", "multi\nline"),
        ("notifications.webhook.headers.Authorization", "Bearer é"),
    ];
    assert_eq!(stored, secrets(&expected));

    assert!(registry().extract_secrets(&new, &stored).is_none());
}

#[test]
fn a_credential_never_takes_the_name_of_another_secret() {
    let name = "profiles.a.api_key";
    let text = "profiles.a.api_key = \"new\"";
    let reference = |name: &str| format!("profiles.a.api_key = {{ secret = \"{name}\" }}");
    assert_eq!(moved(text, &[(name, "new")]).0, reference(name));
    let second = format!("{name}-2");
    let (new, stored) = moved(text, &[(name, "old")]);
    assert_eq!(new, reference(&second));
    assert_eq!(stored, secrets(&[(&second, "new")]));
    let third = format!("{name}-3");
    let taken = [(name, "old"), (&second, "older")];
    assert_eq!(moved(text, &taken).0, reference(&third));
}

/// A directory that goes when the test ends.
struct Directory(PathBuf);

impl Directory {
    fn new(name: &str) -> Self {
        let name = format!("steady-settings-{name}-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_value_is_resolved_from_the_file_the_environment_or_the_store() {
    let directory = Directory::new("resolve");
    let file = directory.0.join("secrets.json");
    let store = SecretStore::new(file.clone());
    let text = r#"
        [profiles.a.env]
        PLAIN = "text"
        PATH = { env = "PATH" }
        STORED = { secret = "stored" }
        UNSET = { env = "STEADY_TEST_NO_SUCH_VARIABLE" }
        UNKNOWN = { secret = "unknown" }
        OWN = { secret = "steady.vapid" }
    "#;
    let settings = registry().load(text, &Default::default()).unwrap();
    let env = &settings.profiles()["a"].env;
    let resolve = |name: &str| store.resolve(&env[name]);
    store.set("stored", "hunter2").unwrap();
    store.set("steady.vapid", "its own").unwrap();

    assert_eq!(resolve("PLAIN").unwrap(), "text");
    assert_eq!(resolve("PATH").unwrap(), std::env::var("PATH").unwrap());
    assert_eq!(resolve("STORED").unwrap(), "hunter2");
    let unset = "STEADY_TEST_NO_SUCH_VARIABLE".to_owned();
    assert_eq!(
        resolve("UNSET"),
        Err(UnresolvedSecret::UnknownVariable(unset))
    );
    let unknown = UnresolvedSecret::UnknownSecret("unknown".to_owned());
    assert_eq!(resolve("UNKNOWN"), Err(unknown));

    // Steady's own code gets at its own secrets, but settings and clients don't.
    let own = UnresolvedSecret::Reserved("steady.vapid".to_owned());
    assert_eq!(resolve("OWN"), Err(own));
    assert_eq!(store.names().unwrap(), ["stored"]);
    let own = store.get("steady.vapid").unwrap();
    assert_eq!(own.as_deref(), Some("its own"));

    // A store that someone broke is neither read nor replaced.
    fs::write(&file, "{\"stored\": 5550123}").unwrap();
    let error = resolve("STORED").unwrap_err().to_string();
    assert!(error.contains("can't be read"), "{error}");
    assert!(!error.contains("5550123"), "{error}");
    store.set("other", "x").unwrap_err();
    assert_eq!(read(&file), "{\"stored\": 5550123}");
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// The settings' text and revision, from Steady.
#[track_caller]
fn text(client: &Client) -> (SettingsRevision, String) {
    let request = client.request(RequestBody::SettingsText);
    match outcome(client, request) {
        Outcome::Result(ResponseBody::SettingsText { revision, text }) => (revision, text),
        other => panic!("not the settings: {other:?}"),
    }
}

fn ask(client: &Client, body: RequestBody) -> Result<ResponseBody, RequestError> {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Result(result) => Ok(result),
        Outcome::Error(error) => Err(error),
    }
}

/// Has Steady make `edits`, and returns the new revision.
fn edit(
    client: &Client,
    base: &SettingsRevision,
    edits: &[SettingsEdit],
) -> Result<SettingsRevision, RequestError> {
    written(ask(
        client,
        RequestBody::SettingsEdit {
            base: base.clone(),
            edits: edits.to_vec(),
        },
    ))
}

fn replace(
    client: &Client,
    base: &SettingsRevision,
    text: &str,
) -> Result<SettingsRevision, RequestError> {
    written(ask(
        client,
        RequestBody::SettingsReplace {
            base: base.clone(),
            text: text.to_owned(),
        },
    ))
}

#[track_caller]
fn written(result: Result<ResponseBody, RequestError>) -> Result<SettingsRevision, RequestError> {
    result.map(|result| match result {
        ResponseBody::SettingsWritten { revision } => revision,
        other => panic!("not written: {other:?}"),
    })
}

fn set_secret(client: &Client, name: &str, value: &str) -> Result<ResponseBody, RequestError> {
    let name = name.to_owned();
    let value = SecretText(value.to_owned());
    ask(client, RequestBody::SecretSet { name, value })
}

fn remove_secret(client: &Client, name: &str) -> Result<ResponseBody, RequestError> {
    let name = name.to_owned();
    ask(client, RequestBody::SecretRemove { name })
}

#[track_caller]
fn secret_names(client: &Client) -> Vec<String> {
    match ask(client, RequestBody::SecretList) {
        Ok(ResponseBody::SecretList { names }) => names,
        other => panic!("not the names: {other:?}"),
    }
}

/// The secrets in the store of `home`, as Steady's own code reads them.
fn stored(home: &Home, name: &str) -> Option<String> {
    SecretStore::new(home.paths().secrets()).get(name).unwrap()
}

#[test]
fn clients_edit_the_settings_by_revision_and_an_outdated_edit_is_a_conflict() {
    let home = Home::new();
    let file = home.paths().settings();
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    let (other, _) = home.connect();

    // The first edit makes the file.
    let (none, empty) = text(&client);
    assert_eq!(empty, "");
    let first = edit(&client, &none, &[set("keep_awake", json!(true))]).unwrap();
    assert_eq!(read(&file), "keep_awake = true\n");
    assert_eq!(mode(&file), 0o600);
    assert_eq!(text(&other), (first.clone(), read(&file)));

    // An edit for the version before, and one that someone's editor got ahead of.
    let days = [set("archive after_days", json!(3))];
    let conflict = edit(&other, &none, &days).unwrap_err();
    assert_eq!(conflict.code, ErrorCode::SettingsConflict);
    fs::write(&file, "# By hand.\nkeep_awake = true\n").unwrap();
    let conflict = edit(&other, &first, &days).unwrap_err();
    assert_eq!(conflict.code, ErrorCode::SettingsConflict);
    let conflict = replace(&other, &first, "").unwrap_err();
    assert_eq!(conflict.code, ErrorCode::SettingsConflict);
    assert_eq!(read(&file), "# By hand.\nkeep_awake = true\n");

    let (revision, _) = text(&other);
    let revision = edit(&other, &revision, &days).unwrap();
    let expected = "# By hand.\nkeep_awake = true\n\n[archive]\nafter_days = 3\n";
    assert_eq!(text(&client), (revision, expected.to_owned()));
}

#[test]
fn an_edit_that_would_break_the_file_is_not_written() {
    let home = Home::new();
    let file = home.paths().settings();
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    let (base, _) = text(&client);
    let good = "[log]\nlevel = \"warn\"\n";
    let base = replace(&client, &base, good).unwrap();

    let edits = [
        set("keep_awake", json!(false)),
        set("log level", json!("loud")),
    ];
    let error = edit(&client, &base, &edits).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidSettings);
    assert!(
        error.message.contains("unknown variant `loud`"),
        "{error:?}"
    );
    let error = edit(&client, &base, &[remove_profile("work")]).unwrap_err();
    assert_eq!(error.code, ErrorCode::UnknownProfile);
    let error = replace(&client, &base, "[log]\nlevel = 3\n").unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidSettings);
    assert!(error.message.starts_with("line 2: "), "{error:?}");
    let error = replace(&client, &base, &"#".repeat(3 << 20)).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidSettings);
    assert_eq!(text(&client), (base, good.to_owned()));

    // A mistake that is there already can be mended.
    fs::write(&file, "[log]\nlevel = \"loud\"\n").unwrap();
    let (base, _) = text(&client);
    edit(&client, &base, &[set("log level", json!("info"))]).unwrap();
    assert_eq!(read(&file), "[log]\nlevel = \"info\"\n");

    // Not a file at all.
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    let error = ask(&client, RequestBody::SettingsText).unwrap_err();
    assert_eq!(error.code, ErrorCode::SettingsFileFailed);
}

#[test]
fn renaming_a_project_rewrites_every_override_key_and_keeps_formatting() {
    let text = "\u{feff}# Mine.\r\n\
[[projects.roots]]\r\n\
path = \"/code\"\r\n\
\r\n\
[projects.\"/old/stead\"] # primary\r\n\
archive.after_days = 30\r\n\
\r\n\
[projects . '/old/stead' . worktree]\r\n\
setup_command = \"bun install\"\r\n\
\r\n\
[projects.\"/other/repo\"]\r\n\
archive.after_days = 10\r\n";
    let expected = "\u{feff}# Mine.\r\n\
[[projects.roots]]\r\n\
path = \"/code\"\r\n\
\r\n\
[projects.\"/new/my stead\"] # primary\r\n\
archive.after_days = 30\r\n\
\r\n\
[projects . \"/new/my stead\" . worktree]\r\n\
setup_command = \"bun install\"\r\n\
\r\n\
[projects.\"/other/repo\"]\r\n\
archive.after_days = 10\r\n";
    let renamed = registry()
        .rename_project(text, "/old/stead", "/new/my stead")
        .unwrap()
        .unwrap();
    assert_eq!(renamed, expected);

    // Dotted keys and inline tables.
    for (input, output) in [
        (
            "projects.\"/old\".archive.after_days = 5\n",
            "projects.\"/new\".archive.after_days = 5\n",
        ),
        (
            "projects = { \"/old\" = { archive = { after_days = 5 } } }\n",
            "projects = { \"/new\" = { archive = { after_days = 5 } } }\n",
        ),
    ] {
        assert_eq!(
            registry()
                .rename_project(input, "/old", "/new")
                .unwrap()
                .as_deref(),
            Some(output),
            "{input}"
        );
    }

    // Absent key is a no-op; colliding destination key is refused.
    assert_eq!(
        registry()
            .rename_project("[archive]\nafter_days = 3\n", "/old", "/new")
            .unwrap(),
        None
    );
    let collision = "[projects.\"/old\"]\narchive.after_days = 1\n\
                     [projects.\"/new\"]\narchive.after_days = 2\n";
    let error = registry()
        .rename_project(collision, "/old", "/new")
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidSettingsEdit);
}

#[test]
fn excluding_a_project_in_roots_appends_to_matching_entries_and_keeps_formatting() {
    let text = "\u{feff}# Mine.\r\n\
[[projects.roots]] # primary\r\n\
path = \"/code\"\r\n\
depth = 2 # two levels\r\n\
\r\n\
[[projects.roots]]\r\n\
path = \"/work\"\r\n\
exclude = [\"old\", \"*/vendor\"] # skip these\r\n\
\r\n\
[[projects.roots]]\r\n\
path = \"/multi\"\r\n\
exclude = [\r\n\
  \"alpha\", # first\r\n\
  \"beta\",\r\n\
]\r\n\
\r\n\
[archive]\r\n\
after_days = 7\r\n";

    let expected = "\u{feff}# Mine.\r\n\
[[projects.roots]] # primary\r\n\
path = \"/code\"\r\n\
depth = 2 # two levels\r\n\
exclude = [\"org/app\"]\r\n\
\r\n\
[[projects.roots]]\r\n\
path = \"/work\"\r\n\
exclude = [\"old\", \"*/vendor\", \"scratch\"] # skip these\r\n\
\r\n\
[[projects.roots]]\r\n\
path = \"/multi\"\r\n\
exclude = [\r\n\
  \"alpha\", # first\r\n\
  \"beta\",\r\n\
  \"gamma\",\r\n\
]\r\n\
\r\n\
[archive]\r\n\
after_days = 7\r\n";

    let updated = registry()
        .exclude_in_roots(
            text,
            &[
                RootExclusion::new(0, "org/app"),
                RootExclusion::new(1, "scratch"),
                RootExclusion::new(2, "gamma"),
            ],
        )
        .unwrap()
        .unwrap();
    assert_eq!(updated, expected);
    assert!(registry().load(&updated, &Default::default()).is_ok());

    // Already excluded paths are a no-op (returns `None`).
    assert_eq!(
        registry()
            .exclude_in_roots(
                &updated,
                &[
                    RootExclusion::new(0, "org/app"),
                    RootExclusion::new(1, "old"),
                ],
            )
            .unwrap(),
        None
    );

    // Empty exclude list, multi-line without trailing comma, and inline-table roots.
    for (input, index, rel, output) in [
        (
            "[[projects.roots]]\npath = \"/a\"\nexclude = [] # none\n",
            0,
            "repo",
            "[[projects.roots]]\npath = \"/a\"\nexclude = [\"repo\"] # none\n",
        ),
        (
            "[[projects.roots]]\npath = \"/a\"\nexclude = [\n  \"one\"\n]\n",
            0,
            "two",
            "[[projects.roots]]\npath = \"/a\"\nexclude = [\n  \"one\",\n  \"two\"\n]\n",
        ),
        (
            "projects.roots = [{ path = \"/a\" }, { path = \"/b\", exclude = [\"x\"] }]\n",
            0,
            "repo",
            "projects.roots = [{ path = \"/a\", exclude = [\"repo\"] }, { path = \"/b\", exclude = [\"x\"] }]\n",
        ),
        (
            "projects.roots = [{ path = \"/a\" }, { path = \"/b\", exclude = [\"x\"] }]\n",
            1,
            "y",
            "projects.roots = [{ path = \"/a\" }, { path = \"/b\", exclude = [\"x\", \"y\"] }]\n",
        ),
        (
            "[[projects.roots]]\npath = \"/a\"\nexclude = [\"\"\"\na\"\"\"]\n",
            0,
            "b",
            "[[projects.roots]]\npath = \"/a\"\nexclude = [\"\"\"\na\"\"\", \"b\"]\n",
        ),
        (
            "[[projects.roots]]\npath = \"/a\"\nexclude = [\n  \"a\" # keep\n  ,\n]\n",
            0,
            "b",
            "[[projects.roots]]\npath = \"/a\"\nexclude = [\n  \"a\" # keep\n  ,\n  \"b\",\n]\n",
        ),
        (
            "[[projects.roots]]\npath = \"/a\"\nexclude = [\n  \"a\"\n,]\n",
            0,
            "b",
            "[[projects.roots]]\npath = \"/a\"\nexclude = [\n  \"a\"\n, \"b\"]\n",
        ),
    ] {
        let got = registry()
            .exclude_in_roots(input, &[RootExclusion::new(index, rel)])
            .unwrap()
            .unwrap();
        assert_eq!(got, output, "{input}");
        assert!(registry().load(&got, &Default::default()).is_ok(), "{got}");
    }

    // Out-of-bounds root index and absolute paths are refused.
    assert_eq!(
        registry()
            .exclude_in_roots(
                "[[projects.roots]]\npath = \"/a\"\n",
                &[RootExclusion::new(1, "repo")],
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidSettingsEdit
    );
    assert_eq!(
        registry()
            .exclude_in_roots(
                "[[projects.roots]]\npath = \"/a\"\n",
                &[RootExclusion::new(0, "/abs")],
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidSettingsEdit
    );
}

#[test]
fn a_linked_file_stays_a_link_and_keeps_its_mode() {
    let home = Home::new();
    let paths = home.paths();
    fs::create_dir_all(&paths.config).unwrap();
    let dotfile = paths.runtime.join("dotfile.toml");
    fs::write(&dotfile, "# Mine.\n").unwrap();
    fs::set_permissions(&dotfile, fs::Permissions::from_mode(0o644)).unwrap();
    symlink(&dotfile, paths.settings()).unwrap();
    let _steady = home.start(home.options());
    let (client, _) = home.connect();

    let (base, _) = text(&client);
    replace(&client, &base, "# Yours.\n").unwrap();
    assert!(fs::symlink_metadata(paths.settings()).unwrap().is_symlink());
    assert_eq!(read(&dotfile), "# Yours.\n");
    assert_eq!(mode(&dotfile), 0o644);
    let left = fs::read_dir(&paths.config).unwrap().count();
    assert_eq!(left, 1, "an unfinished file stays behind");
}

#[test]
fn a_repeated_edit_gets_the_first_answer_and_is_not_made_again() {
    let home = Home::new();
    let steady = home.start(home.options());
    let (client, _) = home.connect();
    let (base, _) = text(&client);
    let body = RequestBody::SettingsEdit {
        base,
        edits: vec![set("keep_awake", json!(true))],
    };
    let id = "017f22e2-79b0-7cc3-98c4-dc0c0c07398f".parse().unwrap();
    let request = client.request_with_client_request_id(body.clone(), Some(id));
    let first = outcome(&client, request);
    assert!(matches!(first, Outcome::Result(_)), "{first:?}");
    drop((client, steady));

    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    let request = client.request_with_client_request_id(body, Some(id));
    assert_eq!(outcome(&client, request), first);
}

#[test]
fn clients_set_list_and_remove_secrets_but_never_see_one() {
    let home = Home::new();
    let file = home.paths().secrets();
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    assert_eq!(secret_names(&client), [""; 0]);

    assert_eq!(
        set_secret(&client, "proxy", "one"),
        Ok(ResponseBody::SecretSet)
    );
    set_secret(&client, "a b", "two\nlines").unwrap();
    set_secret(&client, "proxy", "three").unwrap();
    assert_eq!(mode(&file), 0o600);
    assert_eq!(secret_names(&client), ["a b", "proxy"]);
    assert_eq!(stored(&home, "proxy").as_deref(), Some("three"));
    assert_eq!(stored(&home, "a b").as_deref(), Some("two\nlines"));

    assert_eq!(
        remove_secret(&client, "proxy"),
        Ok(ResponseBody::SecretRemoved)
    );
    let error = remove_secret(&client, "proxy").unwrap_err();
    assert_eq!(error.code, ErrorCode::UnknownSecret);
    assert_eq!(secret_names(&client), ["a b"]);

    // One that is put back with a mode that is too open.
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    secret_names(&client);
    assert_eq!(mode(&file), 0o600);
}

#[test]
fn a_secret_needs_a_name_and_a_value_and_steadys_own_are_out_of_reach() {
    let home = Home::new();
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    let own = SecretStore::new(home.paths().secrets());
    own.set("steady.vapid", "its own").unwrap();

    let long_name = "n".repeat(257);
    let long = "x".repeat(64 * 1024 + 1);
    for (name, value) in [
        ("", "x"),
        (" ", "x"),
        ("a\nb", "x"),
        (long_name.as_str(), "x"),
        ("a", ""),
        ("a", long.as_str()),
        ("steady.vapid", "x"),
        ("steady.other", "x"),
    ] {
        let error = set_secret(&client, name, value).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidSecret, "{name:?}");
    }
    let error = remove_secret(&client, "steady.vapid").unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidSecret);
    assert_eq!(secret_names(&client), [""; 0]);
    assert_eq!(stored(&home, "steady.vapid").as_deref(), Some("its own"));
}

#[test]
fn a_credential_that_a_client_sends_goes_into_the_store_and_not_into_the_file() {
    let home = Home::new();
    let file = home.paths().settings();
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    let (base, _) = text(&client);
    let key = [set_in(profile("agy"), "api_key", json!("sk-1"))];
    let base = edit(&client, &base, &key).unwrap();
    let expected = "[profiles.agy]\napi_key = { secret = \"profiles.agy.api_key\" }\n";
    assert_eq!(text(&client), (base.clone(), expected.to_owned()));
    assert_eq!(secret_names(&client), ["profiles.agy.api_key"]);

    replace(&client, &base, "[profiles.agy]\napi_key = \"sk-2\"\n").unwrap();
    assert_eq!(
        read(&file),
        "[profiles.agy]\napi_key = { secret = \"profiles.agy.api_key-2\" }\n"
    );
    let second = stored(&home, "profiles.agy.api_key-2");
    assert_eq!(second.as_deref(), Some("sk-2"));
}

#[test]
fn a_credential_typed_into_the_file_moves_into_the_store() {
    let home = Home::new();
    let file = home.paths().settings();
    fs::create_dir_all(home.paths().config).unwrap();
    let typed = |key: &str| format!("# Mine.\n[profiles.agy]\napi_key = '{key}' # mine\n");
    let moved = |name: &str| {
        format!("# Mine.\n[profiles.agy]\napi_key = {{ secret = \"{name}\" }} # mine\n")
    };

    // Before Steady starts, and while it runs.
    fs::write(&file, typed("sk-1")).unwrap();
    let _steady = home.start(home.options());
    assert_eq!(read(&file), moved("profiles.agy.api_key"));
    fs::write(&file, typed("sk-2")).unwrap();
    wait_for("the reference", || {
        (read(&file) == moved("profiles.agy.api_key-2")).then_some(())
    });
    assert_eq!(
        stored(&home, "profiles.agy.api_key").as_deref(),
        Some("sk-1")
    );
    let second = stored(&home, "profiles.agy.api_key-2");
    assert_eq!(second.as_deref(), Some("sk-2"));
    assert_eq!(mode(&home.paths().secrets()), 0o600);
}
