//! `steady.toml`: the text goes in, and the settings that apply or the reason it is refused come
//! out. `golden/settings/schema.json` is the file's JSON Schema. Change it only when the settings
//! change on purpose, with `UPDATE_SCHEMA=1`.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use stead_daemon::settings::sections::{
    AgyAuth, AnsiColor, Archive, DefaultModel, EnvironmentIdentity, FollowUp, Git, Harness,
    KeepAwake, Listen, Log, LogLevel, NewWorkspace, NotificationKind, Notifications, OptionValue,
    Profile, ProfileInstructions, ProfileMcp, ProfileUsage, ProjectClones, ProjectRoots, Refine,
    SecretReference, SecretValue, Span, Terminal, TextGeneration, Threads, Titles, Usage, Web,
    WebhookFormat, Workflows, Worktree,
};
use stead_daemon::settings::{Registry, Section, Settings, SettingsError, registry};
use stead_harness::AccessLevel;

fn load(text: &str) -> Settings {
    load_with_projects(text, &[])
}

/// Loads `text` for a Steady that has these Projects.
fn load_with_projects(text: &str, projects: &[&str]) -> Settings {
    let projects = projects.iter().map(|&path| path.to_owned()).collect();
    registry()
        .load(text, &projects)
        .unwrap_or_else(|error| panic!("{error}"))
}

fn refused(text: &str) -> SettingsError {
    match registry().load(text, &BTreeSet::new()) {
        Ok(_) => panic!("it is taken:\n{text}"),
        Err(error) => error,
    }
}

fn warnings(settings: &Settings) -> Vec<String> {
    settings
        .warnings()
        .iter()
        .map(ToString::to_string)
        .collect()
}

#[test]
fn an_empty_file_gives_every_default() {
    let settings = load("");
    assert_eq!(warnings(&settings), [""; 0]);
    assert_eq!(settings.get::<Log>().level, LogLevel::Info);
    assert_eq!(settings.get::<Harness>().oom_score_adj, 500);
    assert_eq!(settings.get::<Listen>().listen.address, None);
    assert_eq!(
        settings.get::<Git>().fetch_interval.0,
        Duration::from_secs(60)
    );
    let threads = settings.get::<Threads>();
    assert_eq!(threads.follow_up, FollowUp::Steer);
    assert_eq!(threads.default_access, AccessLevel::FullAccess);
    assert_eq!(threads.default_workspace, NewWorkspace::Checkout);
    assert!(threads.continue_after_interruption);
    let titles = settings.get::<Titles>();
    assert_eq!((titles.auto, titles.refine), (true, Refine::Once));
    let archive = settings.get::<Archive>();
    assert_eq!((archive.after_days, archive.on_pr_close), (7, true));
    let worktree = settings.get::<Worktree>();
    assert_eq!(worktree.branch_prefix, "stead");
    assert!(worktree.fetch_base && worktree.cleanup);
    assert_eq!(worktree.cleanup_after_days, 7);
    let web = settings.get::<Web>();
    assert_eq!((web.enabled, web.dir.as_deref()), (false, None));
    let notifications = settings.get::<Notifications>();
    assert!(notifications.needs_you && notifications.turn_finished);
    assert!(notifications.thread_failed && notifications.run_failed);
    assert!(!notifications.resumed_at_reset && !notifications.run_finished);
    assert!(notifications.webhook.is_none());
    let workflows = settings.get::<Workflows>();
    assert!(!workflows.enabled);
    assert!(workflows.typecheck);
    assert_eq!(workflows.tsc, None);
    assert_eq!(
        workflows.resume_after,
        [
            Span::from_secs(5 * 60),
            Span::from_secs(10 * 60),
            Span::from_secs(30 * 60),
            Span::from_secs(60 * 60),
        ]
    );
    assert!(settings.profiles().is_empty());
}

#[test]
fn a_project_override_beats_the_environment_which_beats_the_default() {
    let settings = load_with_projects(
        r#"
        [worktree]
        branch_prefix = "env"
        cleanup_after_days = 3

        [projects."/code/stead".worktree]
        branch_prefix = "project"
        setup_command = "bun install"
        "#,
        &["/code/stead"],
    );
    assert_eq!(warnings(&settings), [""; 0]);

    let environment = settings.get::<Worktree>();
    assert_eq!(environment.branch_prefix, "env");
    assert_eq!(environment.cleanup_after_days, 3);
    assert!(environment.fetch_base);
    assert_eq!(environment.setup_command, None);

    let project = settings.for_project::<Worktree>("/code/stead");
    assert_eq!(project.branch_prefix, "project");
    assert_eq!(project.cleanup_after_days, 3);
    assert!(project.fetch_base);
    assert_eq!(project.setup_command.as_deref(), Some("bun install"));

    let other = settings.for_project::<Worktree>("/code/other");
    assert_eq!(other, environment);
}

#[test]
fn a_project_replaces_a_whole_setting_even_when_that_is_a_table() {
    let settings = load_with_projects(
        r#"
        text_generation = { profile = "claude", model = "haiku" }

        [threads.default_model]
        profile = "fake"
        model = "opus"
        options = { effort = "high", fast = true }

        [projects."/code/stead"]
        text_generation.profile = "pi"
        threads = { default_model = { profile = "pi" }, default_access = "supervised" }
        "#,
        &["/code/stead"],
    );
    assert_eq!(warnings(&settings), [""; 0]);
    let threads = settings.get::<Threads>();
    let options = [
        ("effort", OptionValue::Choice("high".to_owned())),
        ("fast", OptionValue::Switch(true)),
    ];
    let model = DefaultModel {
        profile: "fake".to_owned(),
        model: Some("opus".to_owned()),
        options: options.map(|(name, value)| (name.to_owned(), value)).into(),
    };
    assert_eq!(threads.default_model, Some(model));

    let threads = settings.for_project::<Threads>("/code/stead");
    let model = threads.default_model.as_ref().unwrap();
    assert_eq!((model.profile.as_str(), &model.model), ("pi", &None));
    assert_eq!(threads.default_access, AccessLevel::Supervised);
    let text = settings.for_project::<TextGeneration>("/code/stead");
    let text = text.text_generation.as_ref().unwrap();
    assert_eq!((text.profile.as_str(), &text.model), ("pi", &None));
}

#[test]
fn the_settings_of_the_environment_are_read() {
    let settings = load(
        r#"
        listen = "0.0.0.0:7333"
        keep_awake = true

        [environment]
        name = "docker-host"
        icon = "D"

        [web]
        allowed_origins = ["https://stead.example"]

        [harness]
        oom_score_adj = 750

        [terminal]
        shell = "/bin/fish"

        [project]
        clone_dir = "/clones"

        [worktree]
        dir = "/worktrees"

        [[projects.roots]]
        path = "/code"

        [[projects.roots]]
        path = "/work"
        depth = 3
        exclude = ["old", "*/vendor"]

        [usage.sources.proxy]
        url = "https://proxy.example/usage"
        headers.Authorization = { secret = "proxy" }
        interval = "1h"

        [notifications]
        turn_finished = false

        [notifications.webhook]
        url = "https://ntfy.example/stead"
        format = "ntfy"
        headers = { Authorization = { env = "NTFY_TOKEN" }, X-Tag = "stead" }
        delay = "2m"

        [workflows]
        enabled = true
        typecheck = false
        tsc = "/opt/ts/bin/tsc"
        resume_after = ["30s", "2m", "60m"]
        "#,
    );
    assert_eq!(warnings(&settings), [""; 0]);
    let listen = &settings.get::<Listen>().listen;
    assert_eq!(listen.address, Some("0.0.0.0:7333".parse().unwrap()));
    assert_eq!(settings.get::<KeepAwake>().keep_awake, Some(true));
    let environment = settings.get::<EnvironmentIdentity>();
    assert_eq!(environment.name.as_deref(), Some("docker-host"));
    assert_eq!(environment.icon.as_deref(), Some("D"));
    let origins = &settings.get::<Web>().allowed_origins;
    assert_eq!(origins, &["https://stead.example"]);
    assert_eq!(settings.get::<Harness>().oom_score_adj, 750);
    let shell = settings.get::<Terminal>().shell.as_deref();
    assert_eq!(shell, Some("/bin/fish"));
    let clone_dir = settings.get::<ProjectClones>().clone_dir.as_deref();
    assert_eq!(clone_dir, Some("/clones"));
    let dir = settings.get::<Worktree>().dir.as_deref();
    assert_eq!(dir, Some("/worktrees"));

    let [code, work] = &settings.get::<ProjectRoots>().roots[..] else {
        panic!("there are two roots");
    };
    assert_eq!((code.path.as_str(), code.depth), ("/code", 1));
    assert_eq!((work.path.as_str(), work.depth), ("/work", 3));
    assert_eq!(work.exclude, ["old", "*/vendor"]);

    let source = &settings.get::<Usage>().sources["proxy"];
    assert_eq!(source.headers["Authorization"], secret("proxy"));
    assert_eq!(source.interval.0, Duration::from_secs(3600));

    let notifications = settings.get::<Notifications>();
    assert!(!notifications.turn_finished && notifications.needs_you);
    let webhook = notifications.webhook.as_ref().unwrap();
    assert_eq!(webhook.format, WebhookFormat::Ntfy);
    assert_eq!(webhook.headers["Authorization"], env("NTFY_TOKEN"));
    let tag = SecretValue::Plain("stead".to_owned());
    assert_eq!(webhook.headers["X-Tag"], tag);
    let kinds = [NotificationKind::NeedsYou, NotificationKind::RunFailed];
    assert_eq!(webhook.kinds, kinds);
    assert_eq!(webhook.delay, Some(Span::from_secs(120)));
    assert!(!webhook.include_snippet);

    let workflows = settings.get::<Workflows>();
    assert!(workflows.enabled);
    assert!(!workflows.typecheck);
    assert_eq!(workflows.tsc.as_deref(), Some("/opt/ts/bin/tsc"));
    assert_eq!(
        workflows.resume_after,
        [
            Span::from_secs(30),
            Span::from_secs(2 * 60),
            Span::from_secs(60 * 60),
        ]
    );
}

#[test]
fn workflows_settings_accept_empty_resume_after_and_reject_project_overrides() {
    let settings = load_with_projects(
        r#"
        [workflows]
        resume_after = []

        [projects."/code/stead".workflows]
        enabled = true
        "#,
        &["/code/stead"],
    );
    assert_eq!(
        warnings(&settings),
        [
            "`projects.\"/code/stead\".workflows.enabled` is ignored, because a Project can't override it"
        ]
    );
    assert_eq!(settings.get::<Workflows>().resume_after, []);
    assert!(!settings.for_project::<Workflows>("/code/stead").enabled);

    let error = refused("[workflows]\nresume_after = [\"5m\", \"soon\"]");
    assert_eq!(error.line, Some(2));
    assert!(error.message.contains("`soon` is not a length of time"));
}

/// `{ secret = "<name>" }`.
fn secret(name: &str) -> SecretValue {
    SecretValue::Reference(SecretReference::Secret(name.to_owned()))
}

/// `{ env = "<name>" }`.
fn env(name: &str) -> SecretValue {
    SecretValue::Reference(SecretReference::Env(name.to_owned()))
}

#[test]
fn a_harness_profile_is_read() {
    let settings = load(
        r#"
        [profiles.work]
        harness = "agy"
        name = "Work"
        color = "bright_blue"
        enabled = false
        binary_path = "/opt/agy"
        args = ["--verbose"]
        env = { HTTPS_PROXY = "http://proxy", TOKEN = { env = "WORK_TOKEN" } }
        home = "/home/me/.agy-work"
        custom_models = ["custom"]
        hidden_models = ["old"]
        model_order = ["new", "custom"]
        favorite_models = ["new"]
        auth_method = "api_key"
        gcp_project = "stead"
        gcp_location = "europe-west1"
        api_key = { secret = "agy" }
        auth_method_id = "oauth"
        usage.account = "me"
        mcp.stead = false
        instructions.stead = false

        [profiles.claude]
        "#,
    );
    assert_eq!(warnings(&settings), [""; 0]);
    let expected = Profile {
        harness: Some("agy".to_owned()),
        name: Some("Work".to_owned()),
        color: Some(AnsiColor::BrightBlue),
        enabled: false,
        binary_path: Some("/opt/agy".to_owned()),
        args: vec!["--verbose".to_owned()],
        env: [
            (
                "HTTPS_PROXY".to_owned(),
                SecretValue::Plain("http://proxy".to_owned()),
            ),
            ("TOKEN".to_owned(), env("WORK_TOKEN")),
        ]
        .into(),
        home: Some("/home/me/.agy-work".to_owned()),
        custom_models: vec!["custom".to_owned()],
        hidden_models: vec!["old".to_owned()],
        model_order: vec!["new".to_owned(), "custom".to_owned()],
        favorite_models: vec!["new".to_owned()],
        auth_method: Some(AgyAuth::ApiKey),
        gcp_project: Some("stead".to_owned()),
        gcp_location: Some("europe-west1".to_owned()),
        api_key: Some(secret("agy")),
        auth_method_id: Some("oauth".to_owned()),
        usage: ProfileUsage {
            account: Some("me".to_owned()),
        },
        mcp: ProfileMcp { stead: false },
        instructions: ProfileInstructions { stead: false },
    };
    assert_eq!(settings.profiles()["work"], expected);
    let bare = &settings.profiles()["claude"];
    assert_eq!(
        (
            bare.enabled,
            &bare.harness,
            bare.mcp.stead,
            bare.instructions.stead,
        ),
        (true, &None, true, true)
    );
}

#[test]
fn the_listener_is_an_address_or_a_table_with_its_public_url() {
    let settings = load(
        r#"
        [listen]
        address = "[::1]:7333"
        public_url = "https://stead.example"
        "#,
    );
    let listen = &settings.get::<Listen>().listen;
    assert_eq!(listen.address, Some("[::1]:7333".parse().unwrap()));
    assert_eq!(listen.public_url.as_deref(), Some("https://stead.example"));
}

#[test]
fn unknown_keys_are_warned_of_and_do_nothing_else() {
    let settings = load_with_projects(
        r#"
        colour = "blue"

        [worktree]
        branch_prefix = "env"
        branch-prefix = "typo"

        [threads.default_model]
        profile = "claude"
        efort = "high"

        [listen]
        port = 7333

        [future_feature]
        enabled = true

        [workflows]
        unknown_flag = true

        [[projects.roots]]
        path = "/code"
        dept = 2

        [projects.stead]
        archive.after_days = "not even read"

        [projects."/code/stead"]
        icon = "S"
        worktree.color = "red"

        [profiles."my work"]
        "a.b" = 1
        usage.acount = "work"
        "#,
        &["/code/stead"],
    );
    assert_eq!(settings.get::<Worktree>().branch_prefix, "env");
    let mut unknown = warnings(&settings);
    unknown.sort_unstable();
    let mut expected = [
        "colour",
        "worktree.branch-prefix",
        "threads.default_model.efort",
        "listen.port",
        "future_feature",
        "workflows.unknown_flag",
        "projects.roots.0.dept",
        "projects.stead",
        r#"projects."/code/stead".icon"#,
        r#"projects."/code/stead".worktree.color"#,
        r#"profiles."my work"."a.b""#,
        r#"profiles."my work".usage.acount"#,
    ]
    .map(|key| format!("unknown setting `{key}`"));
    expected.sort_unstable();
    assert_eq!(unknown, expected);
}

#[test]
fn settings_in_the_wrong_scope_are_warned_of_and_ignored() {
    let settings = load_with_projects(
        r#"
        [worktree]
        setup_command = "bun install"

        [projects."/code/stead"]
        log.level = "debug"
        "#,
        &["/code/stead"],
    );
    let expected = [
        "`worktree.setup_command` is ignored, because it only goes under \
         `[projects.\"<repo path>\"]`",
        "`projects.\"/code/stead\".log.level` is ignored, because a Project can't override it",
    ];
    assert_eq!(warnings(&settings), expected);
    assert_eq!(settings.get::<Worktree>().setup_command, None);
    let log = settings.for_project::<Log>("/code/stead");
    assert_eq!(log.level, LogLevel::Info);
}

#[test]
fn an_option_that_the_default_models_harness_cannot_have_is_warned_of() {
    let settings = load_with_projects(
        r#"
        [threads.default_model]
        profile = "work"
        options = { effort = true, fast = true, turbo = "yes", "a b" = true }

        [profiles.work]
        harness = "fake"

        [projects."/code/stead"]
        threads.default_model = { profile = "claude", options = { effort = "high", fast = true, turbo = true } }

        [projects."/code/other"]
        threads.default_access = "supervised"

        [projects."/code/unknown".threads.default_model]
        profile = "fake-unknown"
        options = { fast = "yes" }
        "#,
        &["/code/stead", "/code/other", "/code/unknown"],
    );
    let valid = "`fast` (true or false), `tier` (\"standard\", \"quick\"), `deep` (true or false), \
                 `style` (\"plain\", \"true\")";
    let expected = [
        format!(
            "`threads.default_model.options.\"a b\"` is ignored, because Fake doesn't offer the \
             model option `a b`; the valid ones are {valid}"
        ),
        "`threads.default_model.options.effort` is ignored, because the effort is text, such as \
         \"high\""
            .to_owned(),
        format!(
            "`threads.default_model.options.turbo` is ignored, because Fake doesn't offer the \
             model option `turbo`; the valid ones are {valid}"
        ),
        "`projects.\"/code/stead\".threads.default_model.options.turbo` is ignored, because Claude \
         Code doesn't offer the model option `turbo`; the valid ones are `ultracode` \
         (true or false), `fast` (true or false)"
            .to_owned(),
    ];
    assert_eq!(warnings(&settings), expected);
}

#[test]
fn overrides_for_no_project_are_kept_with_a_warning() {
    let text = r#"
        [projects."/code/stead".archive]
        after_days = 1

        [projects."/code/gone".archive]
        after_days = 2
    "#;
    let settings = load_with_projects(text, &["/code/stead"]);
    let expected = ["no Project has its repository at `/code/gone`"];
    assert_eq!(warnings(&settings), expected);
    let archive = settings.for_project::<Archive>("/code/gone");
    assert_eq!(archive.after_days, 2);
}

#[test]
fn renamed_keys_are_read_under_their_old_names() {
    let settings = load_with_projects(
        r#"
        [settle]
        after_days = 3
        on_pr_close = false

        [archive]
        on_pr_close = true

        [projects."/code/stead"]
        settle.after_days = 30
        "#,
        &["/code/stead"],
    );
    let archive = settings.get::<Archive>();
    assert_eq!((archive.after_days, archive.on_pr_close), (3, true));
    let archive = settings.for_project::<Archive>("/code/stead");
    assert_eq!((archive.after_days, archive.on_pr_close), (30, true));
    let expected = [
        "`settle.after_days` is now called `archive.after_days`",
        "`settle.on_pr_close` is ignored, because `archive.on_pr_close` replaces it",
        "`projects.\"/code/stead\".settle.after_days` is now called \
         `projects.\"/code/stead\".archive.after_days`",
    ];
    assert_eq!(warnings(&settings), expected);
}

#[test]
fn a_mistake_anywhere_refuses_the_whole_file_and_says_where_it_is() {
    for (line, text, message) in [
        (2, "[log]\nlevel = \"loud\"", "unknown variant `loud`"),
        (2, "keep_awake = true\nkeep_awake = false", "duplicate key"),
        (2, "\n[log", "unclosed table"),
        (1, "worktree = 3", "`worktree` has to be a table"),
        (1, "projects = 3", "`projects` has to be a table"),
        (1, "profiles = []", "`profiles` has to be a table"),
        (
            2,
            "\nprofiles.work = 3",
            "`profiles.work` has to be a table",
        ),
        (
            1,
            "listen = \":7333\"",
            "`:7333` is not an IP address and a port",
        ),
        (
            1,
            "listen = { address = \"here\" }",
            "invalid socket address",
        ),
        (
            2,
            "[git]\nfetch_interval = \"often\"",
            "`often` is not a length of time",
        ),
        (
            2,
            "[git]\nfetch_interval = \"+5m\"",
            "`+5m` is not a length of time",
        ),
        (2, "[git]\nfetch_interval = \"0s\"", "at least \"1s\""),
        (
            3,
            "[[projects.roots]]\npath = \"/a\"\ndepth = 4",
            "from 1 to 3, not 4",
        ),
        (1, "[[projects.roots]]\ndepth = 1", "missing field `path`"),
        (
            2,
            "[projects.\"/a\"]\narchive.after_days = -1",
            "invalid value",
        ),
        (
            2,
            "[projects.\"/a\"]\narchive = 1",
            "`projects.\"/a\".archive` has to be a table",
        ),
        (2, "[settle]\nafter_days = \"soon\"", "invalid type"),
        (
            2,
            "[profiles.work]\ncolor = \"mauve\"",
            "unknown variant `mauve`",
        ),
        // These do nothing where they are, but still have to be good.
        (1, "worktree.setup_command = 3", "invalid type: integer"),
        (
            1,
            "projects.\"/a\".log.level = \"loud\"",
            "unknown variant `loud`",
        ),
        (
            2,
            "[harness]\noom_score_adj = 1001",
            "from 0 to 1000, not 1001",
        ),
        (2, "[harness]\noom_score_adj = -1", "from 0 to 1000, not -1"),
        (
            2,
            "archive.after_days = 1\nsettle.after_days = \"x\"",
            "invalid type",
        ),
    ] {
        let error = refused(text);
        assert!(error.message.contains(message), "{text}\n{error}");
        assert_eq!(error.line, Some(line), "{text}\n{error}");
    }
}

#[test]
fn a_mistake_about_a_secret_does_not_give_it_away() {
    for text in [
        "[profiles.work]\napi_key = 5550123",
        "[profiles.work]\napi_key = { secret = 5550123 }",
        "[profiles.work]\napi_key = { secret = \"a\", env = \"5550123\" }",
        "[profiles.work]\nenv = \"TOKEN=5550123\"",
        "[profiles.work]\nenv = { TOKEN = [\"5550123\"] }",
        "[notifications.webhook]\nheaders = \"Authorization: 5550123\"\nurl = \"\"",
    ] {
        let error = refused(text);
        assert_eq!(error.line, Some(2), "{text}\n{error}");
        assert!(!error.to_string().contains("5550123"), "{text}\n{error}");
    }
    let settings = load("profiles.work.api_key = \"5550123\"");
    let profile = &settings.profiles()["work"];
    let api_key = SecretValue::Plain("5550123".to_owned());
    assert_eq!(profile.api_key, Some(api_key));
    assert!(!format!("{profile:?}").contains("5550123"));
}

#[test]
fn a_mistake_in_a_long_value_is_cut_short() {
    let error = refused(&format!("log.level = \"{}\"", "é".repeat(1 << 20)));
    assert!(error.message.starts_with("unknown variant `éé"));
    assert!(error.message.len() < 1100, "{}", error.message.len());
}

/// Settings of another feature, in a table of their own.
#[derive(Default, Deserialize, JsonSchema)]
#[serde(default)]
struct ExtraFeature {
    enabled: bool,
}

impl Section for ExtraFeature {
    const TABLE: Option<&'static str> = Some("extra_feature");
}

/// Settings of another feature, in a table that [`Web`] is in too.
#[derive(Default, Deserialize, JsonSchema)]
#[serde(default)]
struct Push {
    push: bool,
    subject: Option<String>,
}

impl Section for Push {
    const TABLE: Option<&'static str> = Some("web");
}

#[test]
fn other_features_add_sections_even_to_a_table_that_is_there() {
    let registry = Registry::builder()
        .section::<Web>()
        .section::<Push>()
        .section::<ExtraFeature>()
        .build();
    let text = r#"
        [web]
        push = true
        allowed_origins = ["https://stead.example"]
        port = 80

        [extra_feature]
        enabled = true
    "#;
    let settings = registry.load(text, &BTreeSet::new()).unwrap();
    assert_eq!(warnings(&settings), ["unknown setting `web.port`"]);
    assert_eq!(settings.get::<Web>().allowed_origins.len(), 1);
    assert!(settings.get::<Push>().push && settings.get::<ExtraFeature>().enabled);
    assert_eq!(settings.get::<Push>().subject, None);

    let tables = &registry.schema()["properties"];
    let mut keys: Vec<_> = tables["web"]["properties"]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["allowed_origins", "dir", "enabled", "push", "subject"]
    );
    let enabled = &tables["extra_feature"]["properties"]["enabled"];
    assert_eq!(enabled["default"], json!(false));
}

#[test]
fn the_json_schema_is_the_golden_one() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/settings/schema.json");
    let schema = registry().schema();
    if std::env::var_os("UPDATE_SCHEMA").is_some() {
        let text = serde_json::to_string_pretty(schema).unwrap();
        std::fs::write(&path, format!("{text}\n")).unwrap();
    }
    let golden: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(schema, &golden);
}
