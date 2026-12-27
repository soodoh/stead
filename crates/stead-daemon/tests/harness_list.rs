//! Seam 1 tests for `harness_list` and `profile_sign_in`: a real Steady, whose PATH has only the
//! scripts that a test installs, driven through `stead-client`.

mod common;

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::{Home, PATIENCE, next_event, outcome, wait_for, write_script};
use serde_json::{Value, json};
use stead_client::{Client, ClientEvent};
use stead_daemon::terminals::EPHEMERAL_IDLE_TIMEOUT;
use stead_protocol::harness::{HarnessBinary, HarnessInfo};
use stead_protocol::open_items::OPEN_ITEMS_RECORD_KIND;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, ResponseBody};
use stead_protocol::stream::SubscriptionId;
use stead_protocol::terminal::{TERMINAL_RECORD_KIND, TerminalId, TerminalKind, TerminalRecord};

/// Makes `script` the program called `name` on Steady's PATH, and returns its path. A probe's PATH
/// is Steady's, so the script gets one that has the system's programs.
fn install(home: &Home, name: &str, script: &str) -> PathBuf {
    let path = home.claude().with_file_name(name);
    write_script(&path, &format!("PATH=/usr/bin:/bin\n{script}"));
    path
}

fn set_up(home: &Home, settings: &str) {
    let path = home.paths().settings();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, settings).unwrap();
}

fn list(client: &Client) -> Vec<HarnessInfo> {
    let request = client.request(RequestBody::HarnessList);
    match outcome(client, request) {
        Outcome::Result(ResponseBody::HarnessList { harnesses }) => harnesses,
        other => panic!("expected a list, got {other:?}"),
    }
}

fn listed(client: &Client, id: &str) -> Value {
    let harnesses = list(client).into_iter();
    let mut found = harnesses.filter(|harness| harness.id == id);
    serde_json::to_value(found.next().unwrap()).unwrap()
}

fn sign_in(client: &Client, profile: &str) -> TerminalId {
    let request = client.request(RequestBody::ProfileSignIn {
        profile: profile.to_owned(),
    });
    match outcome(client, request) {
        Outcome::Result(ResponseBody::ProfileSignInStarted { terminal_id }) => terminal_id,
        other => panic!("expected a sign-in Terminal, got {other:?}"),
    }
}

/// Waits until the Environment index's record of `terminal` is there, or isn't.
fn wait_for_record(
    client: &Client,
    index: SubscriptionId,
    terminal: &TerminalId,
    is_there: bool,
) -> Option<TerminalRecord> {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some((_, records)) = client.environment_index(index) {
            let record = records.get(TERMINAL_RECORD_KIND, terminal.as_str());
            if record.is_some() == is_there {
                return record.map(|record| serde_json::from_value(record.clone()).unwrap());
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "the record never got there or went");
        let _ = client
            .events()
            .recv_timeout(left.min(Duration::from_millis(50)));
    }
}

#[test]
fn every_harness_is_listed_with_its_binary_its_version_and_its_profiles() {
    let home = Home::new();
    let claude = install(&home, "claude", "echo '2.1.348 (Claude Code)'");
    let work = install(&home, "work-claude", "echo '2.0.0 (Claude Code)'");
    // It says its version only without what starts its ACP mode.
    let gemini = install(&home, "gemini", "[ \"$*\" = --version ] && echo 0.74.1");
    let agent = install(&home, "agent", "[ \"$*\" = 'run --version' ] && echo 1.2.3");
    let silent = install(&home, "kimi", "exit 1");
    set_up(
        &home,
        &format!(
            r#"
            [profiles.work]
            harness = "claude"
            name = "Work"
            enabled = false
            binary_path = "{}"

            [profiles.gone]
            harness = "pi"
            binary_path = "/nowhere/pi"

            [profiles.agent]
            harness = "acp"
            binary_path = "{}"
            args = ["run"]

            [profiles.odd]
            harness = "nobody"
            "#,
            work.display(),
            agent.display(),
        ),
    );
    let _steady = home.start(home.options());
    let (client, _) = home.connect();

    let harnesses = list(&client);
    let ids: Vec<_> = harnesses.iter().map(|harness| &*harness.id).collect();
    assert_eq!(
        ids,
        [
            "claude", "pi", "agy", "gemini", "opencode", "copilot", "grok", "freehand", "amp",
            "codex", "cursor", "muse", "kiro", "fx", "devin", "droid", "kimi", "omp", "acp",
        ]
    );
    let json = |id: &str| {
        let harness = harnesses.iter().find(|harness| harness.id == id);
        serde_json::to_value(harness.unwrap()).unwrap()
    };

    let tested = json!({ "type": "found", "path": claude, "version": "2.1.348", "tested": true });
    assert_eq!(
        json("claude"),
        json!({
            "id": "claude",
            "name": "Claude Code",
            "binary": tested,
            "tested_versions": "2.1.348",
            "signs_in": true,
            "profiles": [
                { "slug": "claude", "configured": false, "enabled": true, "binary": tested },
                {
                    "slug": "work",
                    "name": "Work",
                    "configured": true,
                    "enabled": false,
                    "binary":
                        { "type": "found", "path": work, "version": "2.0.0", "tested": false },
                },
            ],
        })
    );
    assert_eq!(
        json("pi"),
        json!({
            "id": "pi",
            "name": "pi",
            "binary": { "type": "missing", "looked_for": "pi" },
            "tested_versions": "1.10.0",
            "signs_in": true,
            "profiles": [
                {
                    "slug": "pi",
                    "configured": false,
                    "enabled": true,
                    "binary": { "type": "missing", "looked_for": "pi" },
                },
                {
                    "slug": "gone",
                    "configured": true,
                    "enabled": true,
                    "binary": { "type": "missing", "looked_for": "/nowhere/pi" },
                },
            ],
        })
    );
    // Stead was tested with no version of an agent that it only drives over ACP.
    let untested = json!({ "type": "found", "path": gemini, "version": "0.74.1", "tested": false });
    assert_eq!(
        json("gemini"),
        json!({
            "id": "gemini",
            "name": "Gemini CLI",
            "binary": untested,
            "signs_in": false,
            "profiles":
                [{ "slug": "gemini", "configured": false, "enabled": true, "binary": untested }],
        })
    );
    // Only the profile says where it is, and its own arguments are needed to run it.
    let at_binary_path =
        json!({ "type": "found", "path": agent, "version": "1.2.3", "tested": false });
    assert_eq!(json("acp")["binary"], at_binary_path);
    assert_eq!(
        json("acp")["profiles"],
        json!([
            {
                "slug": "acp",
                "configured": false,
                "enabled": true,
                "binary": { "type": "missing" },
            },
            { "slug": "agent", "configured": true, "enabled": true, "binary": at_binary_path },
        ])
    );
    assert_eq!(
        json("kimi")["binary"],
        json!({ "type": "found", "path": silent, "tested": false })
    );
    let signs_in = harnesses.iter().filter(|harness| harness.signs_in);
    let signs_in: Vec<_> = signs_in.map(|harness| &*harness.id).collect();
    assert_eq!(signs_in, ["claude", "pi", "agy"]);
}

#[test]
fn a_profile_with_a_harnesss_id_takes_the_place_of_its_own() {
    let home = Home::new();
    install(&home, "claude", "echo 2.1.348");
    let pi = install(&home, "pi", "echo 1.10.0");
    set_up(
        &home,
        "[profiles.claude]\nharness = \"pi\"\n[profiles.pi]\nname = \"Mine\"\n",
    );
    let _steady = home.start(home.options());
    let (client, _) = home.connect();

    let claude = listed(&client, "claude");
    assert_eq!(claude["binary"]["version"], "2.1.348");
    assert_eq!(claude["profiles"], json!([]));
    let binary = json!({ "type": "found", "path": pi, "version": "1.10.0", "tested": true });
    assert_eq!(
        listed(&client, "pi")["profiles"],
        json!([
            {
                "slug": "pi",
                "name": "Mine",
                "configured": true,
                "enabled": true,
                "binary": binary,
            },
            { "slug": "claude", "configured": true, "enabled": true, "binary": binary },
        ])
    );
}

#[test]
fn a_slow_harness_holds_up_only_the_list() {
    let home = Home::new();
    let go = home.paths().data.join("go");
    let wait = format!("while [ ! -e '{}' ]; do sleep 0.02; done", go.display());
    install(&home, "pi", &format!("{wait}; echo 1.10.0"));
    let _steady = home.start(home.options());
    let (client, _) = home.connect();

    let listing = client.request(RequestBody::HarnessList);
    let text = client.request(RequestBody::SettingsText);
    let mut answered = Vec::new();
    while answered.len() < 2 {
        if let ClientEvent::Response { request_id, .. } = next_event(&client) {
            answered.push(request_id);
            fs::write(&go, "").unwrap();
        }
    }
    assert_eq!(answered, [text, listing]);
}

#[test]
fn a_version_is_asked_for_again_after_a_minute_or_when_the_binary_changes() {
    let home = Home::new();
    let asked = home.paths().data.join("asked");
    let says = |version: &str| {
        let log = format!("echo {version} >> '{}'", asked.display());
        install(&home, "pi", &format!("{log}; echo {version}"));
    };
    says("1.10.0");
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    let version = || listed(&client, "pi")["binary"]["version"].clone();
    let times_asked = || fs::read_to_string(&asked).unwrap().lines().count();

    assert_eq!((version(), times_asked()), (json!("1.10.0"), 1));
    assert_eq!((version(), times_asked()), (json!("1.10.0"), 1));
    home.advance_clock(Duration::from_secs(60));
    assert_eq!((version(), times_asked()), (json!("1.10.0"), 2));
    // Its modification time has to differ, however coarse the file system's clock is.
    std::thread::sleep(Duration::from_millis(20));
    says("1.11.0");
    assert_eq!((version(), times_asked()), (json!("1.11.0"), 3));
}

/// A pi whose TUI writes what it got to `<data>/tui` and runs until `<data>/done` is there, and
/// whose version is in `<data>/version`.
fn install_pi(home: &Home) -> PathBuf {
    let data = home.paths().data;
    fs::create_dir_all(home.claude().with_file_name("user")).unwrap();
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("version"), "1.10.0\n").unwrap();
    let script = format!(
        r#"cd_was=$(pwd -P)
        cd '{}'
        if [ "$*" = '--verbose --version' ] || [ "$*" = --version ]; then
            echo asked >> asked
            exec cat version
        fi
        echo "$cd_was|$*|$PI_CODING_AGENT_DIR|$FOO|${{STEAD_THREAD-none}}" > tui.part
        mv tui.part tui
        while [ ! -e done ]; do sleep 0.02; done"#,
        data.display()
    );
    install(home, "pi", &script);
    data
}

#[test]
fn a_sign_in_runs_the_harnesss_tui_until_it_exits_and_its_version_is_asked_for_again() {
    let home = Home::new();
    let data = install_pi(&home);
    set_up(
        &home,
        r#"
        [profiles.work]
        harness = "pi"
        home = "/homes/work"
        args = ["--verbose"]
        env.FOO = "bar"
        "#,
    );
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let version = || listed(&client, "pi")["profiles"][1]["binary"]["version"].clone();
    assert_eq!(version(), "1.10.0");

    let terminal = sign_in(&client, "work");
    let record = wait_for_record(&client, index, &terminal, true).unwrap();
    assert_eq!(record.kind, TerminalKind::SignIn);
    assert!(record.ephemeral);
    assert_eq!((record.project_id, record.thread_id), (None, None));
    let (_, records) = client.environment_index(index).unwrap();
    assert!(records.of_kind(OPEN_ITEMS_RECORD_KIND).next().is_none());

    let tui = wait_for("the TUI", || fs::read_to_string(data.join("tui")).ok());
    let user_home = fs::canonicalize(home.claude().with_file_name("user")).unwrap();
    assert_eq!(
        tui,
        format!("{}|--verbose|/homes/work|bar|none\n", user_home.display())
    );

    fs::write(data.join("version"), "1.11.0\n").unwrap();
    assert_eq!(version(), "1.10.0", "nobody asked again yet");
    fs::write(data.join("done"), "").unwrap();
    wait_for_record(&client, index, &terminal, false);
    wait_for("the new version", || (version() == "1.11.0").then_some(()));
    wait_for("the holder's end", || {
        home.holder_sockets().is_empty().then_some(())
    });
}

#[test]
fn a_sign_in_that_nobody_watches_ends_after_ten_minutes() {
    let home = Home::new();
    let data = install_pi(&home);
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();

    let terminal = sign_in(&client, "pi");
    wait_for_record(&client, index, &terminal, true);
    wait_for("the TUI", || data.join("tui").exists().then_some(()));
    home.advance_clock(EPHEMERAL_IDLE_TIMEOUT - Duration::from_secs(1));
    std::thread::sleep(Duration::from_millis(150));
    assert!(wait_for_record(&client, index, &terminal, true).is_some());
    assert!(!data.join("asked").exists());

    home.advance_clock(Duration::from_secs(1));
    wait_for_record(&client, index, &terminal, false);
    wait_for("the probe", || data.join("asked").exists().then_some(()));
}

#[test]
fn a_repeated_sign_in_is_answered_with_the_terminal_that_runs() {
    let home = Home::new();
    install_pi(&home);
    let _steady = home.start(home.options());
    let (first, _) = home.connect();
    let (second, _) = home.connect();
    let key = "017f22e2-79b0-7cc3-98c4-dc0c0c07398f".parse().unwrap();
    let answers = [&first, &second].map(|client| {
        let profile = "pi".to_owned();
        let body = RequestBody::ProfileSignIn { profile };
        let request = client.request_with_client_request_id(body, Some(key));
        outcome(client, request)
    });
    assert!(matches!(
        answers[0],
        Outcome::Result(ResponseBody::ProfileSignInStarted { .. })
    ));
    assert_eq!(answers[0], answers[1]);
    assert_eq!(home.holder_sockets().len(), 1);
}

#[test]
fn a_sign_in_gets_the_settings_that_its_harness_reads_from_its_home() {
    let home = Home::new();
    let agy_home = home.paths().data.join("agy-home");
    let settings = agy_home.join("antigravity-cli/settings.json");
    let args = home.paths().data.join("args");
    install(
        &home,
        "agy",
        &format!(
            "cp '{}' '{args}.json'; echo \"$*\" > '{args}.part'; mv '{args}.part' '{args}'",
            settings.display(),
            args = args.display()
        ),
    );
    set_up(
        &home,
        &format!(
            "[profiles.agy]\nhome = \"{}\"\nauth_method = \"personal\"\n",
            agy_home.display()
        ),
    );
    let _steady = home.start(home.options());
    let (client, _) = home.connect();

    sign_in(&client, "agy");
    let ran_with = wait_for("the TUI", || fs::read_to_string(&args).ok());
    assert_eq!(ran_with, format!("--gemini_dir {}\n", agy_home.display()));
    let read = fs::read_to_string(args.with_file_name("args.json")).unwrap();
    let read: Value = serde_json::from_str(&read).unwrap();
    assert_eq!(read["auth"]["type"], "oauth-personal");
}

#[test]
fn a_sign_in_that_cannot_start_says_why() {
    let home = Home::new();
    install(&home, "gemini", "echo 0.74.1");
    install(&home, "agy", "echo 1.6.4");
    set_up(&home, "[profiles.agy]\nauth_method = \"business\"\n");
    let _steady = home.start(home.options());
    let (client, _) = home.connect();

    for (profile, code, problem) in [
        ("nobody", ErrorCode::UnknownProfile, "`nobody`"),
        (
            "pi",
            ErrorCode::ProfileUnavailable,
            "isn't on Steady's PATH",
        ),
        ("gemini", ErrorCode::SignInUnsupported, "Gemini CLI"),
        ("agy", ErrorCode::SignInUnsupported, "`business`"),
    ] {
        let request = client.request(RequestBody::ProfileSignIn {
            profile: profile.to_owned(),
        });
        let Outcome::Error(error) = outcome(&client, request) else {
            panic!("{profile} signed in");
        };
        assert_eq!(error.code, code, "{profile}");
        assert!(error.message.contains(problem), "{}", error.message);
    }
    assert!(home.holder_sockets().is_empty());
    assert!(matches!(
        list(&client)[0].binary,
        HarnessBinary::Missing { .. }
    ));
}
