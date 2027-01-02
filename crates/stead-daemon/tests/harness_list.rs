//! Seam 1 tests for `harness_list` and `profile_sign_in`: a real Steady, whose PATH has only the
//! scripts that a test installs, driven through `stead-client`.

mod common;

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Home, PATIENCE, next_event, outcome, wait_for, write_script};
use serde_json::{Value, json};
use stead_client::{Client, ClientEvent};
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_daemon::terminals::EPHEMERAL_IDLE_TIMEOUT;
use stead_protocol::harness::{HarnessBinary, HarnessInfo};
use stead_protocol::open_items::{OPEN_ITEMS_RECORD_KIND, OpenItemsRecord};
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, ResponseBody};
use stead_protocol::stream::SubscriptionId;
use stead_protocol::terminal::{
    NewTabPosition, TERMINAL_RECORD_KIND, TerminalId, TerminalKind, TerminalOpen,
    TerminalOpenPlacement, TerminalRecord,
};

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
            instructions.stead = false

            [profiles.gone]
            harness = "pi"
            binary_path = "/nowhere/pi"

            [profiles.agent]
            harness = "acp"
            binary_path = "{}"
            args = ["run"]

            [profiles.unset]
            harness = "agy"
            binary_path = "{}"
            api_key = {{ secret = "none" }}

            [profiles.odd]
            harness = "nobody"
            "#,
            work.display(),
            agent.display(),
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

    let stead_instructions = stead_harness::instructions::build();
    let user_home = (home.variables())("HOME").map(PathBuf::from).unwrap();
    let claude_key = format!("claude:{}", user_home.join(".claude").display());
    let pi_key = format!("pi:{}", user_home.join(".pi/agent").display());
    let gemini_key = format!("gemini:{}", user_home.display());
    let acp_key = format!("acp:{}", user_home.display());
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
                {
                    "slug": "claude",
                    "configured": false,
                    "enabled": true,
                    "binary": tested,
                    "instructions": stead_instructions,
                    "continuation_key": claude_key,
                    "billing_account": claude_key,
                },
                {
                    "slug": "work",
                    "name": "Work",
                    "configured": true,
                    "enabled": false,
                    "binary":
                        { "type": "found", "path": work, "version": "2.0.0", "tested": false },
                    "continuation_key": claude_key,
                    "billing_account": claude_key,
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
                    "instructions": stead_instructions,
                    "continuation_key": pi_key,
                    "billing_account": pi_key,
                },
                {
                    "slug": "gone",
                    "configured": true,
                    "enabled": true,
                    "binary": { "type": "missing", "looked_for": "/nowhere/pi" },
                    "instructions": stead_instructions,
                    "continuation_key": pi_key,
                    "billing_account": pi_key,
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
            "profiles": [{
                "slug": "gemini",
                "configured": false,
                "enabled": true,
                "binary": untested,
                "instructions": stead_instructions,
                "continuation_key": gemini_key,
                "billing_account": gemini_key,
            }],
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
                "instructions": stead_instructions,
                "continuation_key": acp_key,
                "billing_account": acp_key,
            },
            {
                "slug": "agent",
                "configured": true,
                "enabled": true,
                "binary": at_binary_path,
                "instructions": stead_instructions,
                "continuation_key": acp_key,
                "billing_account": acp_key,
            },
        ])
    );
    assert_eq!(
        json("kimi")["binary"],
        json!({ "type": "found", "path": silent, "tested": false })
    );
    // Without its secret, nothing of it is run.
    assert_eq!(
        json("agy")["binary"],
        json!({ "type": "found", "path": agent, "tested": false })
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
    let stead_instructions = stead_harness::instructions::build();
    let user_home = (home.variables())("HOME").map(PathBuf::from).unwrap();
    let pi_key = format!("pi:{}", user_home.join(".pi/agent").display());
    assert_eq!(
        listed(&client, "pi")["profiles"],
        json!([
            {
                "slug": "pi",
                "name": "Mine",
                "configured": true,
                "enabled": true,
                "binary": binary,
                "instructions": stead_instructions,
                "continuation_key": pi_key,
                "billing_account": pi_key,
            },
            {
                "slug": "claude",
                "configured": true,
                "enabled": true,
                "binary": binary,
                "instructions": stead_instructions,
                "continuation_key": pi_key,
                "billing_account": pi_key,
            },
        ])
    );
}

#[test]
fn profiles_report_custom_home_continuation_key_and_billing_account() {
    let home = Home::new();
    let custom = home.paths().data.join("custom-claude");
    fs::create_dir_all(&custom).unwrap();
    let custom_slash = home.paths().data.join("custom-slash");
    fs::create_dir_all(&custom_slash).unwrap();
    install(&home, "claude", "echo 2.1.348");
    set_up(
        &home,
        &format!(
            r#"
            [profiles.alt]
            harness = "claude"
            home = "{}"
            [profiles.alt.usage]
            account = "team-acct"
            [profiles.slash]
            harness = "claude"
            home = "{}/"
            "#,
            custom.display(),
            custom_slash.display(),
        ),
    );
    let _steady = home.start(home.options());
    let (client, _) = home.connect();

    let claude = listed(&client, "claude");
    let profiles = claude["profiles"].as_array().unwrap();
    let alt = profiles.iter().find(|p| p["slug"] == "alt").unwrap();
    assert_eq!(
        alt["continuation_key"],
        format!("claude:{}", custom.display())
    );
    assert_eq!(alt["billing_account"], "team-acct");
    let slash = profiles.iter().find(|p| p["slug"] == "slash").unwrap();
    let normalized = format!("claude:{}", custom_slash.display());
    assert_eq!(slash["continuation_key"], normalized);
    assert_eq!(slash["billing_account"], normalized);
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
fn each_list_asks_every_different_launch_once() {
    let home = Home::new();
    let asked = home.paths().data.join("asked");
    let version = home.paths().data.join("version");
    let script = format!(
        "echo asked >> '{}'; cat '{}'",
        asked.display(),
        version.display()
    );
    install(&home, "pi", &script);
    set_up(&home, "[profiles.same]\nharness = \"pi\"\n");
    let _steady = home.start(home.options());
    let (client, _) = home.connect();

    for (times, says) in [(1, "1.10.0"), (2, "1.11.0")] {
        fs::write(&version, says).unwrap();
        let pi = listed(&client, "pi");
        for at in ["/binary", "/profiles/0/binary", "/profiles/1/binary"] {
            let binary = pi.pointer(at).unwrap();
            assert_eq!(binary["version"], says);
            assert_eq!(binary["tested"], says == "1.10.0");
        }
        let asked = fs::read_to_string(&asked).unwrap();
        assert_eq!(asked.lines().count(), times);
    }
}

/// Opens a shell in a new Tab of a new Thread, in a new Project.
fn open_shell(home: &Home, client: &Client) -> TerminalId {
    let repo = home.paths().data.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let made = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .status();
    assert!(made.unwrap().success());
    let path = repo.to_str().unwrap().to_owned();
    let ask = |body| match outcome(client, client.request(body)) {
        Outcome::Result(result) => result,
        Outcome::Error(error) => panic!("{error:?}"),
    };
    ask(RequestBody::ProjectAdd {
        path: path.clone(),
        title: None,
    });
    let ResponseBody::ThreadCreated { thread } = ask(RequestBody::ThreadCreate {
        cwd: path,
        title: None,
        options: None,
        workspace: None,
    }) else {
        panic!("no Thread");
    };
    let ResponseBody::TerminalOpened { terminal_id } =
        ask(RequestBody::TerminalOpen(Box::new(TerminalOpen {
            thread_id: Some(thread.id),
            command: Some("sleep 60".to_owned()),
            placement: Some(TerminalOpenPlacement::NewTab {
                position: NewTabPosition::End,
            }),
            ..TerminalOpen::default()
        })))
    else {
        panic!("no Terminal");
    };
    terminal_id
}

/// A pi whose TUI writes what it got to `<data>/tui` and runs until `<data>/done` is there. It makes
/// `<data>/asked` when it is asked for its version.
fn install_pi(home: &Home) -> PathBuf {
    let data = home.paths().data;
    fs::create_dir_all(home.claude().with_file_name("user")).unwrap();
    fs::create_dir_all(&data).unwrap();
    let script = format!(
        r#"cd_was=$(pwd -P)
        cd '{}'
        if [ "$*" = '--verbose --version' ] || [ "$*" = --version ]; then
            echo asked >> asked
            echo 1.10.0
            exit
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
    let _steady = home.start(Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    });
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let shell = open_shell(&home, &client);

    let terminal = sign_in(&client, "work");
    let record = wait_for_record(&client, index, &terminal, true).unwrap();
    assert_eq!(record.kind, TerminalKind::SignIn);
    assert!(record.ephemeral);
    assert_eq!((record.project_id, record.thread_id), (None, None));
    // The shell, which was opened before it, is in the Open items.
    let (_, records) = client.environment_index(index).unwrap();
    let open: Vec<_> = records.of_kind(OPEN_ITEMS_RECORD_KIND).collect();
    assert_eq!(open.len(), 1);
    let open: OpenItemsRecord = serde_json::from_value(open[0].1.clone()).unwrap();
    assert_eq!(open.terminals, [shell]);

    let tui = wait_for("the TUI", || fs::read_to_string(data.join("tui")).ok());
    let user_home = fs::canonicalize(home.claude().with_file_name("user")).unwrap();
    assert_eq!(
        tui,
        format!("{}|--verbose|/homes/work|bar|none\n", user_home.display())
    );

    assert!(!data.join("asked").exists());
    fs::write(data.join("done"), "").unwrap();
    wait_for_record(&client, index, &terminal, false);
    wait_for("the probe", || data.join("asked").exists().then_some(()));
    wait_for("the end of its holder, but not of the shell's", || {
        (home.holder_sockets().len() == 1).then_some(())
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
    // It exits at once, so Steady soon asks it for its version, and the quota monitor asks for
    // `agy usage`; neither may count as the TUI.
    let script = format!(
        r#"case "$*" in
            --version) echo 1.6.4; exit ;;
            *" usage --output-format json") exit ;;
        esac
        cp '{}' '{args}.json'
        echo "$*" > '{args}.part'
        mv '{args}.part' '{args}'"#,
        settings.display(),
        args = args.display()
    );
    install(&home, "agy", &script);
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

#[test]
fn a_version_probe_does_not_inherit_multiplexer_environment_variables() {
    let mut scratch = common::process::Scratch::new();
    let seen = scratch.root.join("probe-env");
    let pi = scratch.bin().join("pi");
    write_script(
        &pi,
        &format!(
            "printf 'TMUX=%s\\nTMUX_PANE=%s\\nZELLIJ=%s\\nZELLIJ_SESSION_NAME=%s\\nZELLIJ_PANE_ID=%s\\nHERDR_ENV=%s\\nHERDR_PANE_ID=%s\\nHERDR_SOCKET_PATH=%s\\nSTY=%s\\n' \
             \"${{TMUX-unset}}\" \"${{TMUX_PANE-unset}}\" \"${{ZELLIJ-unset}}\" \
             \"${{ZELLIJ_SESSION_NAME-unset}}\" \"${{ZELLIJ_PANE_ID-unset}}\" \
             \"${{HERDR_ENV-unset}}\" \"${{HERDR_PANE_ID-unset}}\" \
             \"${{HERDR_SOCKET_PATH-unset}}\" \"${{STY-unset}}\" > '{}'\n\
             echo 1.10.0",
            seen.display()
        ),
    );
    let child = scratch
        .steady(&["serve"])
        .env("PATH", scratch.bin())
        .env("TMUX", "/tmp/tmux-1000/default,123,0")
        .env("TMUX_PANE", "%1")
        .env("ZELLIJ", "0")
        .env("ZELLIJ_SESSION_NAME", "main")
        .env("ZELLIJ_PANE_ID", "7")
        .env("HERDR_ENV", "1")
        .env("HERDR_PANE_ID", "pane-1")
        .env("HERDR_SOCKET_PATH", "/tmp/herdr.sock")
        .env("STY", "12345.pts-0.host")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn steady serve");
    scratch.serve = Some(child);
    scratch.wait_until_accepting();

    let client = scratch.connect();
    let pi_info = listed(&client, "pi");
    assert_eq!(pi_info["binary"]["version"], "1.10.0");
    assert_eq!(
        fs::read_to_string(&seen).unwrap(),
        "TMUX=unset\nTMUX_PANE=unset\nZELLIJ=unset\nZELLIJ_SESSION_NAME=unset\nZELLIJ_PANE_ID=unset\nHERDR_ENV=unset\nHERDR_PANE_ID=unset\nHERDR_SOCKET_PATH=unset\nSTY=unset\n"
    );
}

#[test]
fn a_version_probe_isolates_ambient_home_var() {
    let test_name = "a_version_probe_isolates_ambient_home_var";
    if !common::in_ambient_harness_env(test_name) {
        return;
    }
    assert_eq!(
        std::env::var("CLAUDE_CONFIG_DIR").as_deref(),
        Ok("/ambient/claude")
    );
    assert_eq!(
        std::env::var("PI_CODING_AGENT_DIR").as_deref(),
        Ok("/ambient/pi")
    );

    let home = Home::new();
    let claude_seen = home.root().join("claude-version.env");
    let pi_seen = home.root().join("pi-version.env");
    let pi_custom_seen = home.root().join("pi-custom-version.env");
    let custom_pi_home = home.root().join("custom-pi");

    install(
        &home,
        "claude",
        &format!(
            "printf '%s\\n' \"${{CLAUDE_CONFIG_DIR-unset}}\" > '{}'\necho '2.1.348 (Claude Code)'",
            claude_seen.display()
        ),
    );
    install(
        &home,
        "pi",
        &format!(
            "printf '%s\\n' \"${{PI_CODING_AGENT_DIR-unset}}\" > '{}'\necho 1.10.0",
            pi_seen.display()
        ),
    );
    let pi_custom_bin = install(
        &home,
        "pi-custom",
        &format!(
            "printf '%s\\n' \"${{PI_CODING_AGENT_DIR-unset}}\" > '{}'\necho 1.10.0",
            pi_custom_seen.display()
        ),
    );
    set_up(
        &home,
        &format!(
            r#"
            [profiles.pi-custom]
            harness = "pi"
            binary_path = "{}"
            home = "{}"
            "#,
            pi_custom_bin.display(),
            custom_pi_home.display(),
        ),
    );
    let _steady = home.start(home.options());
    let (client, _) = home.connect();

    let harnesses = list(&client);
    assert!(harnesses.iter().any(|h| h.id == "claude"));
    assert!(harnesses.iter().any(|h| h.id == "pi"));
    assert_eq!(fs::read_to_string(&claude_seen).unwrap(), "unset\n");
    assert_eq!(fs::read_to_string(&pi_seen).unwrap(), "unset\n");
    assert_eq!(
        fs::read_to_string(&pi_custom_seen).unwrap(),
        format!("{}\n", custom_pi_home.display())
    );
}

#[test]
fn a_sign_in_isolates_ambient_home_var() {
    let test_name = "a_sign_in_isolates_ambient_home_var";
    if !common::in_ambient_harness_env(test_name) {
        return;
    }
    assert_eq!(
        std::env::var("PI_CODING_AGENT_DIR").as_deref(),
        Ok("/ambient/pi")
    );

    let home = Home::new();
    let data = home.paths().data;
    let work_pi_home = home.root().join("work-pi");
    fs::create_dir_all(home.root().join("user")).unwrap();
    fs::create_dir_all(&data).unwrap();
    install(
        &home,
        "pi",
        &format!(
            r#"case "$*" in
    *--version) echo 1.10.0; exit ;;
    --work) tag=work ;;
    --cleared) tag=cleared ;;
    *) tag=default ;;
esac
printf '%s\n' "${{PI_CODING_AGENT_DIR-unset}}" > '{data}/'"$tag"'.env.part'
mv '{data}/'"$tag"'.env.part' '{data}/'"$tag"'.env'
while [ ! -e '{data}/done' ]; do sleep 0.02; done"#,
            data = data.display()
        ),
    );
    set_up(
        &home,
        &format!(
            r#"
            [profiles.work]
            harness = "pi"
            home = "{}"
            args = ["--work"]

            [profiles.cleared]
            harness = "pi"
            args = ["--cleared"]
            env.PI_CODING_AGENT_DIR = ""
            "#,
            work_pi_home.display()
        ),
    );
    let _steady = home.start(Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    });
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();

    let default_term = sign_in(&client, "pi");
    let work_term = sign_in(&client, "work");
    let cleared_term = sign_in(&client, "cleared");

    assert_eq!(
        wait_for("default sign-in env", || fs::read_to_string(
            data.join("default.env")
        )
        .ok()),
        "unset\n"
    );
    assert_eq!(
        wait_for("work sign-in env", || fs::read_to_string(
            data.join("work.env")
        )
        .ok()),
        format!("{}\n", work_pi_home.display())
    );
    assert_eq!(
        wait_for("cleared sign-in env", || fs::read_to_string(
            data.join("cleared.env")
        )
        .ok()),
        "\n"
    );

    fs::write(data.join("done"), "").unwrap();
    for term in [default_term, work_term, cleared_term] {
        wait_for_record(&client, index, &term, false);
    }
}
