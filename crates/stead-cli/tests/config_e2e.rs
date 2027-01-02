//! End-to-end tests for `stead config` and `stead secret` against a real `steady`.

mod common;

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use common::app_driver::{AppDriver, SteadTui};
use common::e2e::E2e;
use common::open_thread::click_on;
use common::pty::Pty;
use common::write_script;
use ratatui::crossterm::event::KeyCode;
use serde_json::{Value, json};
use stead_client::ClientEvent;

#[track_caller]
fn run(mut command: Command, code: i32) -> Output {
    let output = command.output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn run_stdin(mut command: Command, input: &[u8], code: i32) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn stead(e2e: &E2e, args: &[&str]) -> Command {
    let mut command = e2e.stead();
    command.args(args).current_dir(e2e.home());
    command
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn json_of(output: &Output) -> Value {
    serde_json::from_str(&stdout(output))
        .unwrap_or_else(|error| panic!("{error}: {:?}", stdout(output)))
}

fn steady_toml(e2e: &E2e) -> PathBuf {
    e2e.home().join("config").join("steady.toml")
}

#[test]
fn env_and_device_config_and_secret_extraction_work_end_to_end() {
    let e2e = E2e::new("cfg-e2e");

    // Device schema and set/get work offline without starting Steady.
    let device_schema = json_of(&run(stead(&e2e, &["config", "--device", "schema"]), 0));
    assert_eq!(
        device_schema["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    run(
        stead(&e2e, &["config", "--device", "set", "diff.layout", "split"]),
        0,
    );
    assert_eq!(
        stdout(&run(
            stead(&e2e, &["config", "--device", "get", "diff.layout"]),
            0
        )),
        "split\n"
    );

    // Environment schema matches Steady's own schema.
    let env_schema = json_of(&run(stead(&e2e, &["config", "schema"]), 0));
    assert_eq!(
        env_schema["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert!(env_schema["properties"]["worktree"]["properties"]["branch_prefix"].is_object());

    // Defaults resolve cleanly on an empty steady.toml, and null defaults report unset (exit 1).
    let project_path = e2e.home().canonicalize().unwrap();
    let project_arg = project_path.to_str().unwrap();
    assert_eq!(
        stdout(&run(stead(&e2e, &["config", "get", "log.level"]), 0)),
        "info\n"
    );
    run(stead(&e2e, &["config", "get", "keep_awake"]), 1);
    assert_eq!(
        stdout(&run(
            stead(
                &e2e,
                &[
                    "config",
                    "get",
                    "worktree.branch_prefix",
                    "--project",
                    project_arg
                ]
            ),
            0
        )),
        "stead\n"
    );

    // Set and get Environment and Project overrides.
    run(stead(&e2e, &["config", "set", "log.level", "debug"]), 0);
    assert_eq!(
        stdout(&run(stead(&e2e, &["config", "get", "log.level"]), 0)),
        "debug\n"
    );

    run(
        stead(&e2e, &["config", "set", "worktree.branch_prefix", "env/"]),
        0,
    );
    assert_eq!(
        stdout(&run(
            stead(
                &e2e,
                &[
                    "config",
                    "get",
                    "worktree.branch_prefix",
                    "--project",
                    project_arg
                ]
            ),
            0
        )),
        "env/\n"
    );
    run(
        stead(
            &e2e,
            &[
                "config",
                "set",
                "worktree.branch_prefix",
                "proj/",
                "--project",
                project_arg,
            ],
        ),
        0,
    );
    assert_eq!(
        stdout(&run(
            stead(
                &e2e,
                &[
                    "config",
                    "get",
                    "worktree.branch_prefix",
                    "--project",
                    project_arg
                ]
            ),
            0
        )),
        "proj/\n"
    );

    // Sensitive literal moves into Steady's secret store and is not left in steady.toml.
    run(
        stead(
            &e2e,
            &[
                "config",
                "set",
                "usage.sources.acme.url",
                "https://example.test/quota",
            ],
        ),
        0,
    );
    let set_secret = run(
        stead(
            &e2e,
            &[
                "config",
                "set",
                "usage.sources.acme.headers.Authorization",
                "Bearer sk-e2e-literal",
            ],
        ),
        0,
    );
    assert!(!stdout(&set_secret).contains("sk-e2e-literal"));
    let on_disk = fs::read_to_string(steady_toml(&e2e)).unwrap();
    assert!(!on_disk.contains("sk-e2e-literal"), "{on_disk}");
    let key_ref = json_of(&run(
        stead(
            &e2e,
            &[
                "config",
                "get",
                "usage.sources.acme.headers.Authorization",
                "--json",
            ],
        ),
        0,
    ));
    assert!(key_ref["secret"].is_string(), "{key_ref}");
    let secret_name = key_ref["secret"].as_str().unwrap();
    let listed = json_of(&run(stead(&e2e, &["secret", "list", "--json"]), 0));
    assert!(
        listed.as_array().unwrap().contains(&json!(secret_name)),
        "{listed}"
    );
}

#[test]
fn env_config_edit_reopens_on_conflict_against_real_steady() {
    let e2e = E2e::new("cfg-edit-e2e");
    run(stead(&e2e, &["config", "set", "log.level", "info"]), 0);

    let file = steady_toml(&e2e);
    let editor = e2e.home().join("edit.sh");
    let count_file = e2e.home().join("count");
    let seen_file = e2e.home().join("seen");
    write_script(
        &editor,
        &format!(
            r#"#!/bin/sh
set -eu
count=0
if [ -f "{count}" ]; then
  count=$(cat "{count}")
fi
count=$((count + 1))
printf '%s' "$count" > "{count}"
if [ "$count" -eq 1 ]; then
  printf '%s\n' '[log]' 'level = "warn"' > "{file}"
  printf '%s\n' '[log]' 'level = "debug"' > "$1"
else
  cp "$1" "{seen}"
  printf '%s\n' '[log]' 'level = "error"' > "$1"
fi
"#,
            count = count_file.display(),
            file = file.display(),
            seen = seen_file.display(),
        ),
    );
    let mut cmd = stead(&e2e, &["config", "edit", "--json"]);
    cmd.env("EDITOR", &editor);
    let out = run(cmd, 0);
    assert_eq!(json_of(&out)["saved"], true);
    let seen = fs::read_to_string(&seen_file).unwrap();
    assert!(seen.contains("# Conflict:"), "{seen}");
    assert!(seen.contains("level = \"warn\""), "{seen}");
    assert_eq!(
        stdout(&run(stead(&e2e, &["config", "get", "log.level"]), 0)),
        "error\n"
    );
}

#[test]
fn secret_cli_manages_steady_secret_store_end_to_end() {
    let e2e = E2e::new("secret-e2e");

    let out = run_stdin(stead(&e2e, &["secret", "set", "proxy"]), b"hunter2\n", 0);
    assert!(!stdout(&out).contains("hunter2"));

    let mut pty_cmd = stead(&e2e, &["secret", "set", "webhook"]);
    pty_cmd.env_remove("VISUAL");
    let mut pty = Pty::spawn(pty_cmd, false);
    pty.wait_until_shown("Secret value for 'webhook':");
    pty.send("tty-secret-99\n");
    assert_eq!(pty.wait().code(), Some(0));
    let screen = pty.screen().contents();
    assert!(!screen.contains("tty-secret-99"), "{screen}");
    assert!(pty.is_cooked());

    assert_eq!(
        json_of(&run(stead(&e2e, &["secret", "list", "--json"]), 0)),
        json!(["proxy", "webhook"])
    );
    run(stead(&e2e, &["secret", "rm", "proxy"]), 0);
    assert_eq!(
        json_of(&run(stead(&e2e, &["secret", "list", "--json"]), 0)),
        json!(["webhook"])
    );
    run(stead(&e2e, &["secret", "rm", "proxy"]), 2);
}

/// Feeds the driver what Steady answers until the screen has `text`.
fn wait_until_shown(driver: &mut AppDriver<SteadTui>, text: &str) {
    while !driver.screen().contains(text) {
        // bare-response-wait: the loop looks at the screen again.
        driver.wait_for(|event| matches!(event, ClientEvent::Response { .. }));
    }
}

/// Moves down to the line that has `text`.
fn go_to(driver: &mut AppDriver<SteadTui>, text: &str) {
    let is_there = |screen: String| {
        let mut lines = screen.lines();
        lines.any(|line| line.contains('›') && line.contains(text))
    };
    for _ in 0..200 {
        if is_there(driver.screen()) {
            return;
        }
        driver.key(KeyCode::Char('j'));
    }
    panic!("nothing selected has {text:?}:\n{}", driver.screen());
}

fn type_and_save(driver: &mut AppDriver<SteadTui>, text: &str) {
    driver.key(KeyCode::Enter);
    text.chars().for_each(|it| driver.key(KeyCode::Char(it)));
    driver.key(KeyCode::Enter);
}

#[test]
fn the_settings_view_edits_and_follows_the_file_of_a_real_steady() {
    let e2e = E2e::new("cfg-view");
    e2e.steady_settings("# Mine\n[archive]\nafter_days = 3 # soon\n");
    let mut driver = AppDriver::new(SteadTui::new("/"), e2e.connect());
    driver.tick();
    // `stead` starts on a new Draft, which would open over the settings.
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogSnapshot { .. }));
    click_on(&mut driver, "⚙ Settings");
    wait_until_shown(&mut driver, "listen");

    go_to(&mut driver, "after_days");
    type_and_save(&mut driver, "0");
    wait_until_shown(&mut driver, "30 · Environment");
    let file = || fs::read_to_string(steady_toml(&e2e)).unwrap();
    assert_eq!(file(), "# Mine\n[archive]\nafter_days = 30 # soon\n");

    // Something else writes the file while a form is open, and then the form saves over it.
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Char('0'));
    fs::write(steady_toml(&e2e), "[archive]\nafter_days = 5\n").unwrap();
    driver.key(KeyCode::Enter);
    wait_until_shown(&mut driver, "It says 5 now.");
    assert_eq!(file(), "[archive]\nafter_days = 5\n");
    driver.key(KeyCode::Enter);
    wait_until_shown(&mut driver, "300 · Environment");
    assert_eq!(file(), "[archive]\nafter_days = 300\n");

    // Without a form, the View follows the file by itself.
    fs::write(steady_toml(&e2e), "[archive]\nafter_days = 8\n").unwrap();
    driver.tick_at(5_000);
    wait_until_shown(&mut driver, "8 · Environment");

    // A credential goes to Steady's own store.
    driver.key(KeyCode::Tab);
    driver.key(KeyCode::Tab);
    wait_until_shown(&mut driver, "agy ·");
    go_to(&mut driver, "agy ·");
    driver.key(KeyCode::Enter);
    go_to(&mut driver, "api_key");
    type_and_save(&mut driver, "hunter2");
    wait_until_shown(&mut driver, "•••••• · Environment");
    assert!(!file().contains("hunter2"), "{}", file());
    assert!(
        file().contains("{ secret = \"profiles.agy.api_key\" }"),
        "{}",
        file()
    );
    let names = stdout(&run(stead(&e2e, &["secret", "list"]), 0));
    assert_eq!(names, "profiles.agy.api_key\n");

    // Stead's instructions show beside their toggle and turn off cleanly against a real Steady.
    go_to(&mut driver, "instructions.stead");
    wait_until_shown(&mut driver, "You are running in Stead");
    driver.key(KeyCode::Enter);
    wait_until_shown(&mut driver, "Nothing is sent.");
    assert!(
        file().contains("[profiles.agy.instructions]\nstead = false"),
        "{}",
        file()
    );
}
