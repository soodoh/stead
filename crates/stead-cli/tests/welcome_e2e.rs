//! End-to-end tests for the welcome wizard (`stead`, `stead welcome`) and `stead migrate`
//! against the real `stead` and `steady` binaries and pinned Claude session fixtures.

mod common;

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

use common::e2e::E2e;
use common::pty::Pty;
use serde_json::{Value, json};

const SESSION_A: &str = "11111111-1111-4111-8111-111111111111";
const SESSION_B: &str = "22222222-2222-4222-8222-222222222222";

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn write_claude_session(
    home: &Path,
    session_id: &str,
    cwd: &Path,
    title: &str,
    user_text: &str,
    reply: &str,
) {
    let slug: String = cwd
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let dir = home.join(".claude/projects").join(slug);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{session_id}.jsonl"));
    let lines = [
        json!({
            "type": "user",
            "uuid": format!("{session_id}-u"),
            "sessionId": session_id,
            "cwd": cwd,
            "timestamp": "2026-12-01T10:00:00.000Z",
            "isSidechain": false,
            "version": "2.1.348",
            "message": { "role": "user", "content": user_text },
        }),
        json!({
            "type": "assistant",
            "uuid": format!("{session_id}-a"),
            "parentUuid": format!("{session_id}-u"),
            "sessionId": session_id,
            "cwd": cwd,
            "timestamp": "2026-12-01T10:00:02.000Z",
            "isSidechain": false,
            "version": "2.1.348",
            "message": {
                "id": format!("msg-{session_id}"),
                "role": "assistant",
                "model": "claude-sonnet-4-6",
                "stop_reason": "end_turn",
                "content": [{ "type": "text", "text": reply }],
            },
        }),
        json!({
            "type": "custom-title",
            "customTitle": title,
        }),
    ];
    let mut text = String::new();
    for line in lines {
        text.push_str(&serde_json::to_string(&line).unwrap());
        text.push('\n');
    }
    let mut file = File::create(path).unwrap();
    file.write_all(text.as_bytes()).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .unwrap();
}

#[test]
fn welcome_runs_on_first_launch_persists_done_and_reopens_with_stead_welcome() {
    let e2e = E2e::new("welcome-e2e");
    let user_projects = e2e.home().parent().unwrap().join("user/Projects/demo");
    fs::create_dir_all(&user_projects).unwrap();
    git(&user_projects, &["init", "-q", "-b", "main"]);
    git(
        &user_projects,
        &["commit", "-q", "--allow-empty", "-m", "init"],
    );

    // First launch has no client-state.json -> opens the welcome wizard.
    let mut command = e2e.stead();
    command.current_dir(e2e.home());
    let mut pty = Pty::spawn(command, true);
    pty.wait_until_shown("Step 1 of 3");
    pty.send("s");
    pty.wait_until_shown("Step 2 of 3");
    pty.send("s");
    pty.wait_until_shown("Step 3 of 3");
    pty.wait_until_shown("~/Projects");
    pty.wait_until_shown("Preview (1 repos): demo");
    pty.send("s");
    pty.wait_until_shown("Command Palette");
    pty.send("\0d");
    assert_eq!(pty.wait().code(), Some(0));

    let state_path = e2e.home().join("state/client-state.json");
    let state: Value = serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(state["welcome_done"], json!(true));

    // Second launch skips the wizard and opens the main shell directly.
    let mut second_cmd = e2e.stead();
    second_cmd.current_dir(e2e.home());
    let mut second = Pty::spawn(second_cmd, true);
    second.wait_until_shown("Command Palette");
    assert!(!second.screen().contents().contains("Step 1 of 3"));
    second.send("\0d");
    assert_eq!(second.wait().code(), Some(0));

    // `stead welcome` always reopens the wizard.
    let mut rerun_cmd = e2e.stead();
    rerun_cmd.arg("welcome").current_dir(e2e.home());
    let mut rerun = Pty::spawn(rerun_cmd, true);
    rerun.wait_until_shown("Step 1 of 3");
    rerun.send("\0d");
    assert_eq!(rerun.wait().code(), Some(0));
}

#[test]
fn migrate_cli_migrates_pinned_claude_sessions_end_to_end() {
    let e2e = E2e::new("migrate-e2e");
    e2e.steady_settings("[archive]\nafter_days = 0\n");
    let user_home = e2e.home().parent().unwrap().join("user");
    let repo = user_home.join("Projects/stead-demo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);

    write_claude_session(
        &user_home,
        SESSION_A,
        &repo,
        "First migrated thread",
        "Hello A",
        "Reply A.",
    );
    write_claude_session(
        &user_home,
        SESSION_B,
        &repo,
        "Second migrated thread",
        "Hello B",
        "Reply B.",
    );

    // Dry run reports counts without creating Threads or Projects.
    let dry_out = e2e
        .stead()
        .env_remove("CLAUDE_CONFIG_DIR")
        .args(["migrate", "--harness", "claude", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(
        dry_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dry_out.stderr)
    );
    let dry: Value = serde_json::from_slice(&dry_out.stdout).unwrap();
    assert_eq!(dry["dry_run"], json!(true), "{dry:#}");
    assert_eq!(
        dry["report"]["overlay"]["type"],
        json!("not_found"),
        "{dry:#}"
    );
    assert_eq!(dry["report"]["sources"][0]["sessions"], json!(2), "{dry:#}");
    assert_eq!(
        dry["report"]["sources"][0]["new_threads"],
        json!(2),
        "{dry:#}"
    );
    assert_eq!(
        dry["report"]["sources"][0]["new_projects"],
        json!(1),
        "{dry:#}"
    );

    let list_before = e2e
        .stead()
        .args(["thread", "list", "--json"])
        .output()
        .unwrap();
    let threads_before: Value = serde_json::from_slice(&list_before.stdout).unwrap();
    assert_eq!(threads_before.as_array().unwrap().len(), 0);

    // Real run creates both Threads and the one Project.
    let real_out = e2e
        .stead()
        .env_remove("CLAUDE_CONFIG_DIR")
        .args(["migrate", "--harness", "claude", "--json"])
        .output()
        .unwrap();
    assert!(
        real_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&real_out.stderr)
    );
    let real: Value = serde_json::from_slice(&real_out.stdout).unwrap();
    assert_eq!(real["dry_run"], json!(false));
    assert_eq!(real["report"]["sources"][0]["sessions"], json!(2));
    assert_eq!(real["report"]["sources"][0]["new_threads"], json!(2));
    assert_eq!(real["report"]["sources"][0]["new_projects"], json!(1));

    let list_after = e2e
        .stead()
        .args(["thread", "list", "--json"])
        .output()
        .unwrap();
    let threads_after: Value = serde_json::from_slice(&list_after.stdout).unwrap();
    let titles: Vec<&str> = threads_after
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["title"].as_str())
        .collect();
    assert!(titles.contains(&"First migrated thread"), "{titles:#?}");
    assert!(titles.contains(&"Second migrated thread"), "{titles:#?}");
}

#[test]
fn migrate_cli_migrates_pinned_pi_fixture_end_to_end() {
    let e2e = E2e::new("migrate-pi-e2e");
    e2e.steady_settings("[archive]\nafter_days = 0\n");
    let user_home = e2e.home().parent().unwrap().join("user");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join(
        "../stead-harness/fixtures/pi/1.10.0/reader/home/sessions/--work--/2026-12-23T17-26-36-883Z_pi-tools.jsonl",
    );
    let dest_dir = user_home.join(".pi/agent/sessions/--work--");
    fs::create_dir_all(&dest_dir).unwrap();
    let dest = dest_dir.join("2026-12-23T17-26-36-883Z_pi-tools.jsonl");
    fs::copy(&fixture, &dest).unwrap();
    File::options()
        .write(true)
        .open(&dest)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .unwrap();

    let dry_out = e2e
        .stead()
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .env_remove("PI_CODING_AGENT_DIR")
        .args(["migrate", "--harness", "pi", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(
        dry_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dry_out.stderr)
    );
    let dry: Value = serde_json::from_slice(&dry_out.stdout).unwrap();
    assert_eq!(dry["dry_run"], json!(true), "{dry:#}");
    assert_eq!(dry["report"]["sources"][0]["sessions"], json!(1), "{dry:#}");
    assert_eq!(
        dry["report"]["sources"][0]["new_threads"],
        json!(1),
        "{dry:#}"
    );

    let real_out = e2e
        .stead()
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .env_remove("PI_CODING_AGENT_DIR")
        .args(["migrate", "--harness", "pi", "--json"])
        .output()
        .unwrap();
    assert!(
        real_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&real_out.stderr)
    );
    let real: Value = serde_json::from_slice(&real_out.stdout).unwrap();
    assert_eq!(real["dry_run"], json!(false), "{real:#}");
    assert_eq!(
        real["report"]["sources"][0]["sessions"],
        json!(1),
        "{real:#}"
    );
    assert_eq!(
        real["report"]["sources"][0]["new_threads"],
        json!(1),
        "{real:#}"
    );

    let list_after = e2e
        .stead()
        .args(["thread", "list", "--json"])
        .output()
        .unwrap();
    let threads_after: Value = serde_json::from_slice(&list_after.stdout).unwrap();
    let titles: Vec<&str> = threads_after
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["title"].as_str())
        .collect();
    assert!(titles.contains(&"Try the tools"), "{titles:#?}");
}
