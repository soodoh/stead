//! Integration tests for `stead config`, `stead secret`, and the reusable `$EDITOR` CAS helper.

mod common;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex};

use common::pty::Pty;
use common::{FakeSteady, Scratch, write_script};
use serde_json::{Value, json};
use stead_cli::AutoStartPolicy;
use stead_cli::build;
use stead_cli::cli::{Cli, ExitStatus as CliExitStatus, run_parsed};
use stead_cli::connect::LocalConnectConfig;
use stead_cli::editor::{
    CasTarget, EditOutcome, EditorError, EditorOptions, NoteKind, ReopenNote, SubmitResult,
    resolve_editor, run_cas_edit, spawn_editor,
};
use stead_protocol::handshake::Build;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::settings::{
    MAX_SECRET_LEN, SecretText, SettingsEdit, SettingsRevision, SettingsScope,
};

struct World {
    steady: FakeSteady,
    scratch: Scratch,
}

impl World {
    fn new(name: &str) -> Self {
        let scratch = Scratch::new(name);
        let steady = FakeSteady::listen(scratch.socket(), build::current());
        Self { steady, scratch }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stead"));
        command
            .args(args)
            .env("STEAD_HOME", self.scratch.home())
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("STEAD_THREAD")
            .env_remove("VISUAL")
            .current_dir(&self.scratch.root);
        command
    }

    fn stead(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn stead_with_stdin(&self, args: &[&str], input: &[u8]) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Err(error) = child.stdin.take().unwrap().write_all(input)
            && error.kind() != std::io::ErrorKind::BrokenPipe
        {
            panic!("failed to write child stdin: {error}");
        }
        child.wait_with_output().unwrap()
    }

    fn bodies(&self) -> Vec<RequestBody> {
        self.steady
            .requests()
            .into_iter()
            .map(|request| request.body)
            .collect()
    }
}

fn offline_command(scratch: &Scratch, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_stead"));
    command
        .args(args)
        .env("STEAD_HOME", scratch.home())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("STEAD_THREAD")
        .env_remove("VISUAL")
        .current_dir(&scratch.root);
    command
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[track_caller]
fn assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        stdout(output),
        stderr(output)
    );
}

fn json_of(output: &Output) -> Value {
    serde_json::from_str(&stdout(output))
        .unwrap_or_else(|error| panic!("{error}: {:?}", stdout(output)))
}

fn test_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "Steady's steady.toml",
        "type": "object",
        "properties": {
            "log": {
                "type": "object",
                "properties": {
                    "level": { "type": "string", "default": "info" }
                }
            },
            "worktree": {
                "type": "object",
                "properties": {
                    "branch_prefix": { "type": "string", "x-project": "overridable" }
                }
            },
            "archive": {
                "type": "object",
                "properties": {
                    "after_days": { "type": "integer", "x-project": "overridable" },
                    "keep": { "type": "boolean", "x-project": "only" }
                }
            },
            "usage": {
                "type": "object",
                "properties": {
                    "api_keys": {
                        "type": "object",
                        "x-sensitive": true,
                        "additionalProperties": { "$ref": "#/$defs/SecretValue" }
                    }
                }
            },
            "projects": {
                "type": "object",
                "additionalProperties": {
                    "type": "object",
                    "properties": {
                        "worktree": {
                            "type": "object",
                            "properties": {
                                "branch_prefix": { "type": "string", "x-project": "overridable" }
                            }
                        },
                        "archive": {
                            "type": "object",
                            "properties": {
                                "after_days": { "type": "integer", "x-project": "overridable" },
                                "keep": { "type": "boolean", "x-project": "only" }
                            }
                        }
                    }
                }
            }
        },
        "$defs": {
            "SecretValue": {
                "anyOf": [
                    { "type": "string" },
                    {
                        "type": "object",
                        "properties": { "secret": { "type": "string" } }
                    }
                ]
            }
        }
    })
}

#[derive(Default)]
struct MemoryTarget {
    rev: u64,
    text: String,
    next_conflict: Option<(u64, String)>,
    next_invalid: Option<String>,
    submitted: Vec<(u64, String)>,
}

impl CasTarget for MemoryTarget {
    type Revision = u64;

    fn load(&mut self) -> Result<(u64, String), EditorError> {
        Ok((self.rev, self.text.clone()))
    }

    fn replace(&mut self, base: &u64, text: &str) -> Result<SubmitResult<u64>, EditorError> {
        self.submitted.push((*base, text.to_owned()));
        if let Some((new_rev, latest)) = self.next_conflict.take() {
            self.rev = new_rev;
            self.text = latest;
            return Ok(SubmitResult::Conflict {
                message: "changed elsewhere".to_owned(),
            });
        }
        if let Some(message) = self.next_invalid.take() {
            return Ok(SubmitResult::Invalid { message });
        }
        if *base != self.rev {
            return Ok(SubmitResult::Conflict {
                message: "stale base".to_owned(),
            });
        }
        self.rev += 1;
        self.text = text.to_owned();
        Ok(SubmitResult::Saved(self.rev))
    }
}

#[test]
fn resolve_editor_prefers_editor_then_visual_then_vi() {
    let pick = |vars: &[(&str, &str)]| {
        let map: BTreeMap<_, _> = vars.iter().copied().collect();
        resolve_editor(|name| map.get(name).map(OsString::from))
    };
    assert_eq!(pick(&[]), "vi");
    assert_eq!(pick(&[("EDITOR", "   "), ("VISUAL", "")]), "vi");
    assert_eq!(pick(&[("VISUAL", "nvim")]), "nvim");
    assert_eq!(pick(&[("EDITOR", "hx"), ("VISUAL", "nvim")]), "hx");
}

#[test]
fn cas_editor_handles_unchanged_conflict_invalid_permissions_and_abort() {
    // Unchanged exits without calling replace.
    let mut target = MemoryTarget {
        rev: 1,
        text: "a = 1\n".to_owned(),
        ..Default::default()
    };
    let mut seen_dir = None;
    let outcome = run_cas_edit(&mut target, &EditorOptions::toml("steady"), |path, note| {
        assert!(note.is_none());
        let file_mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir_mode = fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
        assert_eq!(dir_mode, 0o700);
        seen_dir = Some(path.parent().unwrap().to_path_buf());
        Ok(ExitStatus::from_raw(0))
    })
    .unwrap();
    assert_eq!(outcome, EditOutcome::Unchanged);
    assert!(target.submitted.is_empty());
    assert!(!seen_dir.unwrap().exists(), "temp dir is cleaned up");

    // Conflict reopens with latest text, saves previous draft, and strips banner on save.
    let mut target = MemoryTarget {
        rev: 1,
        text: "a = 1\n".to_owned(),
        next_conflict: Some((2, "b = 2\n".to_owned())),
        ..Default::default()
    };
    let mut calls = 0;
    let outcome = run_cas_edit(&mut target, &EditorOptions::toml("steady"), |path, note| {
        calls += 1;
        let content = fs::read_to_string(path).unwrap();
        if calls == 1 {
            assert!(note.is_none());
            fs::write(path, "a = 9\n").unwrap();
        } else {
            let note = note.unwrap();
            assert_eq!(note.kind, NoteKind::Conflict);
            let prev = note.previous_draft.as_ref().unwrap();
            assert_eq!(fs::read_to_string(prev).unwrap(), "a = 9\n");
            assert!(
                content.contains("# Conflict: changed elsewhere"),
                "{content}"
            );
            assert!(content.contains("b = 2\n"), "{content}");
            fs::write(path, format!("{content}a = 9\n")).unwrap();
        }
        Ok(ExitStatus::from_raw(0))
    })
    .unwrap();
    assert_eq!(outcome, EditOutcome::Saved(3));
    assert_eq!(
        target.submitted,
        [(1, "a = 9\n".to_owned()), (2, "b = 2\na = 9\n".to_owned())]
    );

    // Invalid content reopens with draft preserved; leaving unchanged errors instead of looping.
    let mut target = MemoryTarget {
        rev: 1,
        text: "a = 1\n".to_owned(),
        next_invalid: Some("line 1: bad value".to_owned()),
        ..Default::default()
    };
    let mut calls = 0;
    let error = run_cas_edit(&mut target, &EditorOptions::toml("steady"), |path, note| {
        calls += 1;
        if calls == 1 {
            fs::write(path, "a = nope\n").unwrap();
        } else {
            let note = note.unwrap();
            assert_eq!(note.kind, NoteKind::Invalid);
            let content = fs::read_to_string(path).unwrap();
            assert!(
                content.contains("# Invalid: line 1: bad value"),
                "{content}"
            );
            assert!(content.contains("a = nope\n"), "{content}");
        }
        Ok(ExitStatus::from_raw(0))
    })
    .unwrap_err();
    assert!(
        matches!(error, EditorError::InvalidUnchanged(_)),
        "{error:?}"
    );
    assert_eq!(calls, 2);

    // Non-comment format passes note out-of-band without injecting text into the file.
    let mut target = MemoryTarget {
        rev: 1,
        text: "{\"k\":1}".to_owned(),
        next_conflict: Some((2, "{\"k\":2}".to_owned())),
        ..Default::default()
    };
    let options = EditorOptions {
        name: "store".to_owned(),
        extension: "json".to_owned(),
        comment_prefix: None,
    };
    let mut calls = 0;
    let outcome = run_cas_edit(&mut target, &options, |path, note: Option<&ReopenNote>| {
        calls += 1;
        let content = fs::read_to_string(path).unwrap();
        if calls == 1 {
            fs::write(path, "{\"k\":3}").unwrap();
        } else {
            assert_eq!(note.unwrap().kind, NoteKind::Conflict);
            assert_eq!(content, "{\"k\":2}");
        }
        Ok(ExitStatus::from_raw(0))
    })
    .unwrap();
    assert_eq!(outcome, EditOutcome::Unchanged);

    // Non-zero editor exit aborts without calling replace.
    let mut target = MemoryTarget {
        rev: 1,
        text: "a = 1\n".to_owned(),
        ..Default::default()
    };
    let error = run_cas_edit(&mut target, &EditorOptions::toml("steady"), |path, _| {
        fs::write(path, "a = 2\n").unwrap();
        Ok(ExitStatus::from_raw(1 << 8))
    })
    .unwrap_err();
    assert!(matches!(error, EditorError::EditorFailed(_)), "{error:?}");
    assert!(target.submitted.is_empty());
}

#[test]
fn device_config_schema_get_set_and_edit_work_without_steady() {
    let scratch = Scratch::new("cfg-device");
    let config_path = scratch.home().join("config").join("config.toml");

    // Schema works with no Steady running.
    let out = offline_command(&scratch, &["config", "--device", "schema"])
        .output()
        .unwrap();
    assert_exit(&out, 0);
    let schema = json_of(&out);
    assert_eq!(
        schema["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert!(schema["properties"]["diff"].is_object());
    assert!(schema["properties"]["keys"].is_object());

    // Defaults work when config.toml does not exist yet.
    let out = offline_command(&scratch, &["config", "--device", "get", "diff.layout"])
        .output()
        .unwrap();
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "unified\n");

    let out = offline_command(
        &scratch,
        &["config", "--device", "get", "--json", "confirm_destructive"],
    )
    .output()
    .unwrap();
    assert_exit(&out, 0);
    assert_eq!(json_of(&out), json!(true));

    // Unset Option fields report exit 1 instead of null with exit 0.
    let out = offline_command(&scratch, &["config", "--device", "get", "keys.prefix"])
        .output()
        .unwrap();
    assert_exit(&out, 1);
    let out = offline_command(
        &scratch,
        &["config", "--device", "get", "--json", "keys.prefix"],
    )
    .output()
    .unwrap();
    assert_exit(&out, 1);
    assert_eq!(json_of(&out), json!(null));

    // Reject incompatible flags.
    let out = offline_command(
        &scratch,
        &["config", "--device", "--env", "local", "schema"],
    )
    .output()
    .unwrap();
    assert_exit(&out, 2);
    let out = offline_command(
        &scratch,
        &[
            "config",
            "--device",
            "get",
            "--project",
            "/tmp",
            "diff.layout",
        ],
    )
    .output()
    .unwrap();
    assert_exit(&out, 2);

    // Preserve comments, handle quoted keys, JSON arrays, and refuse null/unknown/invalid values.
    fs::create_dir_all(config_path.parent().unwrap()).unwrap();
    fs::write(&config_path, "# keep me\nfuture_unknown = 42\n").unwrap();

    let out = offline_command(&scratch, &["config", "--device", "get", "future_unknown"])
        .output()
        .unwrap();
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "42\n");

    let out = offline_command(
        &scratch,
        &[
            "config",
            "--device",
            "set",
            "diff.layout",
            "split",
            "--json",
        ],
    )
    .output()
    .unwrap();
    assert_exit(&out, 0);
    assert_eq!(
        json_of(&out),
        json!({ "key": "diff.layout", "value": "split" })
    );

    let out = offline_command(
        &scratch,
        &[
            "config",
            "--device",
            "set",
            "diff.collapse",
            r#"["*.lock","*.snap"]"#,
        ],
    )
    .output()
    .unwrap();
    assert_exit(&out, 0);

    let out = offline_command(
        &scratch,
        &[
            "config",
            "--device",
            "set",
            r#"keys.global."prefix N""#,
            "new_thread",
        ],
    )
    .output()
    .unwrap();
    assert_exit(&out, 0);

    let out = offline_command(
        &scratch,
        &[
            "config",
            "--device",
            "get",
            r#"keys.global."prefix N""#,
            "--json",
        ],
    )
    .output()
    .unwrap();
    assert_exit(&out, 0);
    assert_eq!(json_of(&out), json!("new_thread"));

    let on_disk = fs::read_to_string(&config_path).unwrap();
    assert!(on_disk.contains("# keep me"), "{on_disk}");
    assert!(on_disk.contains("future_unknown = 42"), "{on_disk}");

    for bad in [
        vec!["config", "--device", "set", "diff.layout", "null"],
        vec!["config", "--device", "set", "dif.layout", "split"],
        vec!["config", "--device", "set", "diff.layout", "bogus"],
        vec!["config", "--device", "get", "no.such.key"],
    ] {
        let out = offline_command(&scratch, &bad).output().unwrap();
        assert_exit(&out, 2);
    }

    // $EDITOR CAS conflict reopening on config.toml.
    let editor = scratch.root.join("fake-editor.sh");
    let count_file = scratch.root.join("count");
    let seen_file = scratch.root.join("seen");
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
  printf '%s\n' '[usage]' 'show = "used"' >> "{cfg}"
  tmp=$(mktemp)
  printf '%s\n' 'confirm_destructive = false' > "$tmp"
  cat "$1" >> "$tmp"
  mv "$tmp" "$1"
else
  cp "$1" "{seen}"
  tmp=$(mktemp)
  sed -n '/^# /p' "$1" > "$tmp"
  printf '%s\n' 'confirm_destructive = false' >> "$tmp"
  sed '/^# /d' "$1" >> "$tmp"
  mv "$tmp" "$1"
fi
"#,
            count = count_file.display(),
            cfg = config_path.display(),
            seen = seen_file.display(),
        ),
    );
    let out = offline_command(&scratch, &["config", "--device", "edit", "--json"])
        .env("EDITOR", &editor)
        .output()
        .unwrap();
    assert_exit(&out, 0);
    assert_eq!(json_of(&out), json!({ "saved": true }));
    let seen = fs::read_to_string(&seen_file).unwrap();
    assert!(seen.contains("# Conflict:"), "{seen}");
    assert!(seen.contains("show = \"used\""), "{seen}");
    let out = offline_command(&scratch, &["config", "--device", "get", "usage.show"])
        .output()
        .unwrap();
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "used\n");
    let out = offline_command(
        &scratch,
        &["config", "--device", "get", "confirm_destructive"],
    )
    .output()
    .unwrap();
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "false\n");
    assert!(!scratch.socket().exists(), "Steady was never started");
}

#[test]
fn env_config_commands_handle_schema_scopes_sensitivity_and_conflicts() {
    let world = World::new("cfg-env");
    let state = Arc::new(Mutex::new((
        1u64,
        "[log]\nlevel = \"debug\"\n[worktree]\nbranch_prefix = \"env/\"\n[usage.api_keys]\nopenai = \"literal-secret\"\n"
            .to_owned(),
        true,
        false,
    )));
    let state_clone = Arc::clone(&state);
    world.steady.respond_with(move |body, _| {
        let mut st = state_clone.lock().unwrap();
        match body {
            RequestBody::SettingsSchema => Some(Outcome::Result(ResponseBody::SettingsSchema {
                schema: test_schema(),
            })),
            RequestBody::SettingsText => Some(Outcome::Result(ResponseBody::SettingsText {
                revision: SettingsRevision::new(format!("r{}", st.0)),
                text: st.1.clone(),
            })),
            RequestBody::SettingsEdit { base, edits } => {
                assert_eq!(base.as_str(), format!("r{}", st.0));
                assert_eq!(edits.len(), 1);
                st.0 += 1;
                Some(Outcome::Result(ResponseBody::SettingsWritten {
                    revision: SettingsRevision::new(format!("r{}", st.0)),
                }))
            }
            RequestBody::SettingsReplace { base, text } => {
                if st.2 {
                    st.2 = false;
                    st.0 += 1;
                    st.1 = "[log]\nlevel = \"warn\"\n".to_owned();
                    return Some(Outcome::Error(RequestError {
                        code: ErrorCode::SettingsConflict,
                        message: "steady.toml has changed since that revision".to_owned(),
                        details: None,
                    }));
                }
                if st.3 {
                    st.3 = false;
                    return Some(Outcome::Error(RequestError {
                        code: ErrorCode::InvalidSettings,
                        message: "line 1: unknown variant".to_owned(),
                        details: None,
                    }));
                }
                assert_eq!(base.as_str(), format!("r{}", st.0));
                st.0 += 1;
                st.1 = text.clone();
                Some(Outcome::Result(ResponseBody::SettingsWritten {
                    revision: SettingsRevision::new(format!("r{}", st.0)),
                }))
            }
            _ => None,
        }
    });

    // Schema.
    let out = world.stead(&["config", "schema"]);
    assert_exit(&out, 0);
    assert_eq!(json_of(&out), test_schema());

    // Env get and project fallback.
    let out = world.stead(&["config", "get", "log.level"]);
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "debug\n");

    let out = world.stead(&[
        "config",
        "get",
        "worktree.branch_prefix",
        "--project",
        "/repo",
    ]);
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "env/\n");

    // Known unset key without default exits 1.
    let out = world.stead(&["config", "get", "archive.after_days", "--json"]);
    assert_exit(&out, 1);
    assert_eq!(json_of(&out), json!(null));

    // Plain literal in x-sensitive setting (scalar or table) is redacted on get.
    let out = world.stead(&["config", "get", "usage.api_keys.openai"]);
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "<redacted>\n");
    assert!(!stdout(&out).contains("literal-secret"));
    let out = world.stead(&["config", "get", "--json", "usage.api_keys"]);
    assert_exit(&out, 0);
    assert_eq!(json_of(&out), json!({ "openai": "<redacted>" }));

    // Env-only key refused for --project; unknown key refused.
    assert_exit(
        &world.stead(&["config", "get", "log.level", "--project", "/repo"]),
        2,
    );
    assert_exit(
        &world.stead(&["config", "set", "log.level", "debug", "--project", "/repo"]),
        2,
    );
    assert_exit(&world.stead(&["config", "set", "lg.level", "debug"]), 2);
    assert_exit(&world.stead(&["config", "set", "log.level", "null"]), 2);

    // Env set with --project sends SettingsScope::Project.
    let out = world.stead(&[
        "config",
        "set",
        "archive.after_days",
        "14",
        "--project",
        "/repo",
        "--json",
    ]);
    assert_exit(&out, 0);
    assert_eq!(json_of(&out)["project"], "/repo");
    assert_eq!(json_of(&out)["revision"], "r2");
    assert!(world.bodies().iter().any(|body| matches!(
        body,
        RequestBody::SettingsEdit {
            base,
            edits
        } if base.as_str() == "r1"
            && edits == &[SettingsEdit::Set {
                scope: SettingsScope::Project { repo_path: "/repo".to_owned() },
                key: vec!["archive".to_owned(), "after_days".to_owned()],
                value: json!(14),
            }]
    )));

    // Sensitive set does not echo the secret value (scalar or nested in a table).
    let out = world.stead(&["config", "set", "usage.api_keys.openai", "sk-never-echo"]);
    assert_exit(&out, 0);
    assert!(!stdout(&out).contains("sk-never-echo"));
    assert!(!stderr(&out).contains("sk-never-echo"));
    let out = world.stead(&[
        "config",
        "set",
        "--json",
        "usage.api_keys",
        r#"{"openai":"sk-table-secret","ref":{"secret":"keep-ref"}}"#,
    ]);
    assert_exit(&out, 0);
    let shown = json_of(&out);
    assert_eq!(
        shown["value"],
        json!({ "openai": "<redacted>", "ref": { "secret": "keep-ref" } })
    );
    assert!(!stdout(&out).contains("sk-table-secret"));

    // Edit reopens on conflict (mentioning secret store caveat) and on invalid_settings.
    state.lock().unwrap().3 = true;
    let editor = world.scratch.root.join("env-editor.sh");
    let count_file = world.scratch.root.join("env-count");
    let conflict_seen = world.scratch.root.join("conflict-seen");
    let invalid_seen = world.scratch.root.join("invalid-seen");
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
case "$count" in
  1) printf '%s\n' '[log]' 'level = "trace"' > "$1" ;;
  2)
    cp "$1" "{conflict_seen}"
    printf '%s\n' '[log]' 'level = "loud"' > "$1"
    ;;
  3)
    cp "$1" "{invalid_seen}"
    printf '%s\n' '[log]' 'level = "error"' > "$1"
    ;;
esac
"#,
            count = count_file.display(),
            conflict_seen = conflict_seen.display(),
            invalid_seen = invalid_seen.display(),
        ),
    );
    let out = world
        .command(&["config", "edit", "--json"])
        .env("EDITOR", &editor)
        .output()
        .unwrap();
    assert_exit(&out, 0);
    assert_eq!(json_of(&out)["saved"], true);
    let conflict = fs::read_to_string(&conflict_seen).unwrap();
    assert!(conflict.contains("# Conflict:"), "{conflict}");
    assert!(conflict.contains("secret store"), "{conflict}");
    assert!(conflict.contains("level = \"warn\""), "{conflict}");
    let invalid = fs::read_to_string(&invalid_seen).unwrap();
    assert!(
        invalid.contains("# Invalid: line 1: unknown variant"),
        "{invalid}"
    );
    assert!(invalid.contains("level = \"loud\""), "{invalid}");
    assert_eq!(state.lock().unwrap().1, "[log]\nlevel = \"error\"\n");

    // Remote --env fails with exit 2.
    assert_exit(&world.stead(&["config", "--env", "prod", "schema"]), 2);
    assert_exit(&world.stead(&["secret", "--env", "prod", "list"]), 2);
}

fn real_schema() -> Value {
    serde_json::from_str(include_str!(
        "../../stead-daemon/tests/golden/settings/schema.json"
    ))
    .unwrap()
}

#[test]
fn secret_redaction_covers_webhook_single_entry_maps_and_ref_siblings() {
    let world = World::new("cfg-redact");
    let mut schema = real_schema();
    // Inject a synthetic Draft 2020-12 `$ref` with sibling `x-sensitive` to test sibling handling.
    schema["properties"]["sibling_secret"] = json!({
        "$ref": "#/$defs/SecretValue",
        "x-sensitive": true
    });
    let file_text = r#"
[notifications.webhook]
url = "https://example.test/hook"
headers = { Authorization = "Bearer sk-hook", secret = "plaintext-secret-header" }

[usage.sources.acme]
url = "https://example.test/quota"
headers = { secret = "plaintext-usage-secret" }

[profiles.work]
api_key = "sk-profile-plain"
"#;
    world.steady.respond_with(move |body, _| match body {
        RequestBody::SettingsSchema => Some(Outcome::Result(ResponseBody::SettingsSchema {
            schema: schema.clone(),
        })),
        RequestBody::SettingsText => Some(Outcome::Result(ResponseBody::SettingsText {
            revision: SettingsRevision::new("r1"),
            text: file_text.to_owned(),
        })),
        RequestBody::SettingsEdit { .. } => Some(Outcome::Result(ResponseBody::SettingsWritten {
            revision: SettingsRevision::new("r2"),
        })),
        _ => None,
    });

    // `get` redacts notifications.webhook, notifications, usage.sources.acme.headers, and api_key.
    for (args, forbidden) in [
        (
            vec!["config", "get", "notifications.webhook", "--json"],
            "sk-hook",
        ),
        (
            vec!["config", "get", "notifications.webhook"],
            "plaintext-secret-header",
        ),
        (vec!["config", "get", "notifications", "--json"], "sk-hook"),
        (
            vec!["config", "get", "usage.sources.acme.headers", "--json"],
            "plaintext-usage-secret",
        ),
        (
            vec!["config", "get", "profiles.work.api_key"],
            "sk-profile-plain",
        ),
    ] {
        let out = world.stead(&args);
        assert_exit(&out, 0);
        assert!(
            !stdout(&out).contains(forbidden),
            "{args:?}: {}",
            stdout(&out)
        );
        assert!(
            stdout(&out).contains("<redacted>"),
            "{args:?}: {}",
            stdout(&out)
        );
    }

    // `set` redacts notifications.webhook, notifications, single-entry secret/env maps, and `$ref` sibling.
    for (args, forbidden) in [
        (
            vec![
                "config",
                "set",
                "notifications.webhook",
                r#"{"url":"https://example.test","headers":{"Authorization":"Bearer sk-live"}}"#,
            ],
            "sk-live",
        ),
        (
            vec![
                "config",
                "set",
                "--json",
                "notifications",
                r#"{"webhook":{"url":"https://example.test","headers":{"Authorization":"Bearer sk-nested"}}}"#,
            ],
            "sk-nested",
        ),
        (
            vec![
                "config",
                "set",
                "--json",
                "usage.sources.acme.headers",
                r#"{"secret":"plaintext-token"}"#,
            ],
            "plaintext-token",
        ),
        (
            vec![
                "config",
                "set",
                "--json",
                "notifications.webhook.headers",
                r#"{"env":"plaintext-env"}"#,
            ],
            "plaintext-env",
        ),
        (
            vec!["config", "set", "sibling_secret", "sk-sibling"],
            "sk-sibling",
        ),
    ] {
        let out = world.stead(&args);
        assert_exit(&out, 0);
        assert!(
            !stdout(&out).contains(forbidden),
            "{args:?}: {}",
            stdout(&out)
        );
    }

    // Valid `{ secret = "..." }` reference on a scalar SecretValue entry stays visible.
    let out = world.stead(&[
        "config",
        "set",
        "--json",
        "usage.sources.acme.headers.Authorization",
        r#"{"secret":"real-ref"}"#,
    ]);
    assert_exit(&out, 0);
    assert_eq!(json_of(&out)["value"], json!({ "secret": "real-ref" }));
}

#[test]
fn schema_defaults_and_whole_key_project_overrides_match_steady() {
    let world = World::new("cfg-defaults");
    let text = Arc::new(Mutex::new(String::new()));
    let text_clone = Arc::clone(&text);
    world.steady.respond_with(move |body, _| match body {
        RequestBody::SettingsSchema => Some(Outcome::Result(ResponseBody::SettingsSchema {
            schema: real_schema(),
        })),
        RequestBody::SettingsText => Some(Outcome::Result(ResponseBody::SettingsText {
            revision: SettingsRevision::new("r1"),
            text: text_clone.lock().unwrap().clone(),
        })),
        _ => None,
    });

    // Empty steady.toml: `$ref` sibling defaults resolve cleanly.
    for (args, expected) in [
        (vec!["config", "get", "log.level"], "info\n"),
        (vec!["config", "get", "git.fetch_interval"], "1m\n"),
        (vec!["config", "get", "threads.follow_up"], "steer\n"),
        (
            vec!["config", "get", "threads.default_workspace"],
            "checkout\n",
        ),
        (vec!["config", "get", "titles.refine"], "once\n"),
        (vec!["config", "get", "usage.sources.acme.interval"], "5m\n"),
        (
            vec!["config", "get", "notifications.webhook.format"],
            "json\n",
        ),
        (
            vec![
                "config",
                "get",
                "worktree.branch_prefix",
                "--project",
                "/repo",
            ],
            "stead\n",
        ),
        (
            vec![
                "config",
                "get",
                "threads.default_workspace",
                "--project",
                "/repo",
            ],
            "checkout\n",
        ),
    ] {
        let out = world.stead(&args);
        assert_exit(&out, 0);
        assert_eq!(stdout(&out), expected, "{args:?}");
    }
    let out = world.stead(&["config", "get", "--json", "profiles.work.usage"]);
    assert_exit(&out, 0);
    assert_eq!(json_of(&out), json!({ "account": null }));

    // Optional properties with `"default": null` and `x-project = "only"` report unset (exit 1).
    for args in [
        vec!["config", "get", "keep_awake"],
        vec!["config", "get", "environment.name"],
        vec!["config", "get", "profiles.work.usage.account"],
        vec![
            "config",
            "get",
            "worktree.setup_command",
            "--project",
            "/repo",
        ],
    ] {
        let out = world.stead(&args);
        assert_exit(&out, 1);
    }

    // Whole-key table overrides replace rather than merge with Environment tables.
    *text.lock().unwrap() = r#"
[threads]
default_access = "supervised"
default_workspace = "worktree"

[threads.default_model]
profile = "claude"
model = "opus"
options = { effort = "high" }

[text_generation]
profile = "claude"
model = "haiku"

[worktree]
branch_prefix = "env/"
fetch_base = false

[archive]
after_days = 14
on_pr_close = false

[projects."/repo".threads]
default_access = "auto"

[projects."/repo".threads.default_model]
profile = "pi"

[projects."/repo".text_generation]
profile = "pi"

[projects."/repo".worktree]
setup_command = "bun i"

[projects."/repo".archive]
after_days = 3
"#
    .to_owned();

    // Section-table queries with `--project` merge Project overrides over Environment keys
    // shallowly (1 level) while whole-key tables replace instead of merging.
    let out = world.stead(&["config", "get", "worktree", "--project", "/repo", "--json"]);
    assert_exit(&out, 0);
    assert_eq!(
        json_of(&out),
        json!({
            "branch_prefix": "env/",
            "fetch_base": false,
            "setup_command": "bun i",
        })
    );

    let out = world.stead(&["config", "get", "archive", "--project", "/repo", "--json"]);
    assert_exit(&out, 0);
    assert_eq!(
        json_of(&out),
        json!({
            "after_days": 3,
            "on_pr_close": false,
        })
    );

    let out = world.stead(&["config", "get", "threads", "--project", "/repo", "--json"]);
    assert_exit(&out, 0);
    assert_eq!(
        json_of(&out),
        json!({
            "default_access": "auto",
            "default_workspace": "worktree",
            "default_model": { "profile": "pi" },
        })
    );

    let out = world.stead(&[
        "config",
        "get",
        "text_generation",
        "--project",
        "/repo",
        "--json",
    ]);
    assert_exit(&out, 0);
    assert_eq!(json_of(&out), json!({ "profile": "pi" }));

    let out = world.stead(&[
        "config",
        "get",
        "threads.default_model",
        "--project",
        "/repo",
        "--json",
    ]);
    assert_exit(&out, 0);
    assert_eq!(json_of(&out), json!({ "profile": "pi" }));

    // A Project without a section table falls back to the Environment section intact.
    let out = world.stead(&["config", "get", "worktree", "--project", "/other", "--json"]);
    assert_exit(&out, 0);
    assert_eq!(
        json_of(&out),
        json!({
            "branch_prefix": "env/",
            "fetch_base": false,
        })
    );

    let out = world.stead(&[
        "config",
        "get",
        "threads.default_model.profile",
        "--project",
        "/repo",
    ]);
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "pi\n");

    let out = world.stead(&[
        "config",
        "get",
        "threads.default_model.options",
        "--project",
        "/repo",
        "--json",
    ]);
    assert_exit(&out, 0);
    assert_eq!(json_of(&out), json!({}));

    for args in [
        vec![
            "config",
            "get",
            "threads.default_model.model",
            "--project",
            "/repo",
        ],
        vec![
            "config",
            "get",
            "threads.default_model.options.effort",
            "--project",
            "/repo",
        ],
        vec![
            "config",
            "get",
            "text_generation.model",
            "--project",
            "/repo",
        ],
    ] {
        let out = world.stead(&args);
        assert_exit(&out, 1);
    }
}

#[test]
fn parse_value_preserves_hash_and_multiline_strings() {
    let world = World::new("cfg-parse-val");
    world.steady.respond_with(|body, _| match body {
        RequestBody::SettingsSchema => Some(Outcome::Result(ResponseBody::SettingsSchema {
            schema: real_schema(),
        })),
        RequestBody::SettingsText => Some(Outcome::Result(ResponseBody::SettingsText {
            revision: SettingsRevision::new("r1"),
            text: String::new(),
        })),
        RequestBody::SettingsEdit { .. } => Some(Outcome::Result(ResponseBody::SettingsWritten {
            revision: SettingsRevision::new("r2"),
        })),
        _ => None,
    });

    for (args, expected) in [
        (
            vec!["config", "set", "profiles.work.api_key", "'abc' #secret"],
            json!("'abc' #secret"),
        ),
        (
            vec![
                "config",
                "set",
                "worktree.setup_command",
                "--project",
                "/repo",
                "\"echo\" # hi",
            ],
            json!("\"echo\" # hi"),
        ),
        (
            vec!["config", "set", "environment.name", "true\nfoo = 1"],
            json!("true\nfoo = 1"),
        ),
        (
            vec![
                "config",
                "set",
                "threads.default_model",
                r#"{ profile = "claude" }"#,
            ],
            json!({ "profile": "claude" }),
        ),
    ] {
        let out = world.stead(&args);
        assert_exit(&out, 0);
        let Some(RequestBody::SettingsEdit { edits, .. }) = world.bodies().into_iter().last()
        else {
            panic!("missing SettingsEdit");
        };
        let SettingsEdit::Set { value, .. } = &edits[0] else {
            panic!("expected SettingsEdit::Set");
        };
        assert_eq!(value, &expected, "{args:?}");
    }
}

#[test]
fn config_edit_preserves_exit_codes_3_and_4_without_double_prefix() {
    use clap::Parser;
    use std::time::Duration;

    // Exit 4: Steady unreachable / disconnected during `load`.
    let scratch = Scratch::new("cfg-edit-exit4");
    let cli = Cli::try_parse_from(["stead", "config", "edit"]).unwrap();
    let cfg = LocalConnectConfig::from_env()
        .with_socket_path(scratch.socket())
        .with_auto_start(AutoStartPolicy::NoAutoStart)
        .with_start_timeout(Duration::from_millis(100));
    let mut stdout_buf = Vec::new();
    let mut stderr_buf = Vec::new();
    let status = run_parsed(&cli, cfg, &mut stdout_buf, &mut stderr_buf);
    assert_eq!(status, CliExitStatus::SteadyUnreachable);

    let world = World::new("cfg-edit-disconnect");
    world.steady.disconnect_clients();
    let cli = Cli::try_parse_from(["stead", "config", "edit"]).unwrap();
    let cfg = LocalConnectConfig::from_env()
        .with_socket_path(world.scratch.socket())
        .with_auto_start(AutoStartPolicy::NoAutoStart)
        .with_start_timeout(Duration::from_millis(100));
    drop(world.steady);
    stderr_buf.clear();
    let status = run_parsed(&cli, cfg, &mut stdout_buf, &mut stderr_buf);
    assert_eq!(status, CliExitStatus::SteadyUnreachable);
    let err = String::from_utf8_lossy(&stderr_buf);
    assert!(!err.contains("stead: stead:"), "{err}");

    // Exit 3: Steady rejects with version mismatch on reconnect during `settings_replace`.
    let scratch = Scratch::new("cfg-edit-exit3");
    let (tx, rx) = std::sync::mpsc::channel();
    let steady1 = FakeSteady::listen(scratch.socket(), build::current());
    steady1.respond_with(move |body, _| match body {
        RequestBody::SettingsText => {
            let _ = tx.send(());
            Some(Outcome::Result(ResponseBody::SettingsText {
                revision: SettingsRevision::new("r1"),
                text: "[log]\nlevel = \"info\"\n".to_owned(),
            }))
        }
        _ => None,
    });
    let swapped = scratch.root.join("swapped");
    let editor = scratch.root.join("wait-and-edit.sh");
    write_script(
        &editor,
        &format!(
            "#!/bin/sh\nwhile [ ! -f \"{swapped}\" ]; do sleep 0.01; done\nprintf '%s\\n' '[log]' 'level = \"debug\"' > \"$1\"\n",
            swapped = swapped.display()
        ),
    );
    let child = std::thread::spawn({
        let home = scratch.home();
        let root = scratch.root.clone();
        let editor = editor.clone();
        move || {
            Command::new(env!("CARGO_BIN_EXE_stead"))
                .args(["config", "edit"])
                .env("STEAD_HOME", home)
                .env_remove("XDG_CONFIG_HOME")
                .env_remove("XDG_STATE_HOME")
                .env_remove("STEAD_THREAD")
                .env_remove("VISUAL")
                .env("EDITOR", editor)
                .current_dir(root)
                .output()
                .unwrap()
        }
    });
    rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
    drop(steady1);
    let wrong_build = Build {
        version: "9.9.9".to_owned(),
        git_sha: "deadbeef".to_owned(),
    };
    let _steady2 = FakeSteady::listen(scratch.socket(), wrong_build);
    fs::write(&swapped, "1").unwrap();
    let out = child.join().unwrap();
    assert_exit(&out, 3);
    assert!(!stderr(&out).contains("stead: stead:"), "{}", stderr(&out));
}

#[test]
fn editor_previous_draft_never_collides_and_spawn_handles_env_prefix() {
    // `options.name = "previous"` must not overwrite the saved conflict draft.
    let mut target = MemoryTarget {
        rev: 1,
        text: "v1\n".to_owned(),
        next_conflict: Some((2, "v2\n".to_owned())),
        ..Default::default()
    };
    let options = EditorOptions {
        name: "previous".to_owned(),
        extension: "toml".to_owned(),
        comment_prefix: Some("# ".to_owned()),
    };
    let mut calls = 0;
    let outcome = run_cas_edit(&mut target, &options, |path, note| {
        calls += 1;
        if calls == 1 {
            fs::write(path, "my-draft\n").unwrap();
        } else {
            let prev = note.unwrap().previous_draft.as_ref().unwrap();
            assert_ne!(prev, path);
            assert_eq!(prev.file_name().unwrap(), "previous.previous.toml");
            assert_eq!(fs::read_to_string(prev).unwrap(), "my-draft\n");
        }
        Ok(ExitStatus::from_raw(0))
    })
    .unwrap();
    assert_eq!(outcome, EditOutcome::Unchanged);

    // `spawn_editor` supports env-prefixed `$EDITOR` values under POSIX `sh`.
    let scratch = Scratch::new("editor-env");
    let file = scratch.root.join("note.txt");
    let status = spawn_editor(
        "FOO=from-env /bin/sh -c 'printf \"%s\" \"$FOO\" > \"$1\"' sh",
        &file,
    )
    .unwrap();
    assert!(status.success());
    assert_eq!(fs::read_to_string(&file).unwrap(), "from-env");
}

#[test]
fn secret_set_list_rm_work_with_stdin_and_hidden_tty_prompt() {
    let world = World::new("secret-cli");
    let secrets = Arc::new(Mutex::new(BTreeMap::<String, String>::new()));
    let secrets_clone = Arc::clone(&secrets);
    world.steady.respond_with(move |body, _| {
        let mut store = secrets_clone.lock().unwrap();
        match body {
            RequestBody::SecretSet { name, value } => {
                store.insert(name.clone(), value.0.clone());
                Some(Outcome::Result(ResponseBody::SecretSet))
            }
            RequestBody::SecretList => Some(Outcome::Result(ResponseBody::SecretList {
                names: store.keys().cloned().collect(),
            })),
            RequestBody::SecretRemove { name } => {
                if name.starts_with("steady.") {
                    return Some(Outcome::Error(RequestError {
                        code: ErrorCode::InvalidSecret,
                        message: "names that start with `steady.` are for Steady's own secrets"
                            .to_owned(),
                        details: None,
                    }));
                }
                match store.remove(name) {
                    Some(_) => Some(Outcome::Result(ResponseBody::SecretRemoved)),
                    None => Some(Outcome::Error(RequestError {
                        code: ErrorCode::UnknownSecret,
                        message: "there is no such secret".to_owned(),
                        details: None,
                    })),
                }
            }
            _ => None,
        }
    });

    // Stdin strips one trailing newline and never echoes the value.
    let out = world.stead_with_stdin(&["secret", "set", "api-key", "--json"], b"  top-secret\n");
    assert_exit(&out, 0);
    assert_eq!(json_of(&out), json!({ "name": "api-key" }));
    assert!(!stdout(&out).contains("top-secret"));
    assert!(!stderr(&out).contains("top-secret"));
    assert_eq!(
        secrets.lock().unwrap().get("api-key").unwrap(),
        "  top-secret"
    );

    // Hidden TTY prompt never echoes the secret and leaves the terminal cooked.
    let mut pty = Pty::spawn(world.command(&["secret", "set", "tty-key"]), false);
    pty.wait_until_shown("Secret value for 'tty-key':");
    assert!(!pty.is_cooked(), "the prompt showed before echo was off");
    pty.send("super-hidden-token\n");
    let status = pty.wait();
    assert_eq!(status.code(), Some(0));
    let screen = pty.screen().contents();
    assert!(!screen.contains("super-hidden-token"), "{screen}");
    assert!(screen.contains("set tty-key"), "{screen}");
    assert!(pty.is_cooked());
    assert_eq!(
        secrets.lock().unwrap().get("tty-key").unwrap(),
        "super-hidden-token"
    );

    // Interrupting or terminating the hidden prompt restores terminal echo and exits with the
    // original signal.
    for (name, sig) in [("interrupted", libc::SIGINT), ("terminated", libc::SIGTERM)] {
        let mut pty = Pty::spawn(world.command(&["secret", "set", name]), false);
        pty.wait_until_shown(&format!("Secret value for '{name}':"));
        assert!(!pty.is_cooked(), "the prompt showed before echo was off");
        pty.signal(sig);
        let status = pty.wait();
        assert_eq!(status.signal(), Some(sig), "signal {sig} for {name}");
        assert!(pty.is_cooked());
    }

    // List and rm.
    let out = world.stead(&["secret", "list", "--json"]);
    assert_exit(&out, 0);
    assert_eq!(json_of(&out), json!(["api-key", "tty-key"]));

    let out = world.stead(&["secret", "list"]);
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "api-key\ntty-key\n");

    let out = world.stead(&["secret", "rm", "api-key", "--json"]);
    assert_exit(&out, 0);
    assert_eq!(json_of(&out), json!({ "name": "api-key" }));

    assert_exit(&world.stead(&["secret", "rm", "missing"]), 2);

    // Name/value validation.
    assert_exit(
        &world.stead_with_stdin(&["secret", "set", "steady.internal"], b"val\n"),
        2,
    );
    assert_exit(&world.stead(&["secret", "rm", "steady.internal"]), 2);
    assert_exit(
        &world.stead_with_stdin(&["secret", "set", " "], b"val\n"),
        2,
    );
    assert_exit(
        &world.stead_with_stdin(&["secret", "set", "empty"], b"\n"),
        2,
    );
    let too_long = vec![b'a'; MAX_SECRET_LEN + 1];
    assert_exit(
        &world.stead_with_stdin(&["secret", "set", "big"], &too_long),
        2,
    );
    // Multi-byte UTF-8 input cut by the read limit still reports length error, not UTF-8 error.
    let multibyte = "é".repeat(MAX_SECRET_LEN);
    let out = world.stead_with_stdin(&["secret", "set", "big-utf8"], multibyte.as_bytes());
    assert_exit(&out, 2);
    assert!(stderr(&out).contains("longer than"), "{}", stderr(&out));
    assert!(world.bodies().iter().any(|body| matches!(
        body,
        RequestBody::SecretSet { name, value }
            if name == "tty-key" && *value == SecretText("super-hidden-token".to_owned())
    )));
}

#[test]
fn pty_wait_drains_output_written_right_before_exit() {
    const MARKER: &str = "final-line-before-exit";
    const IN_PTY: &str = "STEAD_TEST_PTY_FINAL_OUTPUT";
    if std::env::var_os(IN_PTY).is_some() {
        let mut stdout = std::io::stdout().lock();
        // Write more than one emulator read chunk so bytes remain buffered when we exit,
        // including terminal queries that `emulate` may read after the slave fd closes.
        let padding = vec![b'.'; 64 * 1024];
        stdout.write_all(&padding).unwrap();
        stdout.write_all(b"\x1b[?u\x1b[c").unwrap();
        writeln!(stdout, "\n{MARKER}").unwrap();
        stdout.flush().unwrap();
        std::process::exit(0);
    }

    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "--nocapture",
            "pty_wait_drains_output_written_right_before_exit",
        ])
        .env(IN_PTY, "1");
    let mut pty = Pty::spawn(command, true);
    let status = pty.wait();
    assert_eq!(status.code(), Some(0));
    let screen = pty.screen().contents();
    assert!(screen.contains(MARKER), "{screen}");
    assert!(pty.has_written(MARKER));
    assert!(pty.is_cooked());
    // Waiting again is idempotent and keeps the cached terminal mode.
    assert_eq!(pty.wait().code(), Some(0));
    assert!(pty.is_cooked());
}
