//! Integration tests for `stead config`, `stead secret`, and the reusable `$EDITOR` CAS helper.

mod common;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex};

use common::pty::Pty;
use common::{FakeSteady, Scratch, wait_for, write_script};
use serde_json::{Value, json};
use stead_cli::build;
use stead_cli::editor::{
    CasTarget, EditOutcome, EditorError, EditorOptions, NoteKind, ReopenNote, SubmitResult,
    resolve_editor, run_cas_edit,
};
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
        child.stdin.take().unwrap().write_all(input).unwrap();
        child.wait_with_output().unwrap()
    }

    fn config_path(&self) -> PathBuf {
        self.scratch.home().join("config").join("config.toml")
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
                    }));
                }
                if st.3 {
                    st.3 = false;
                    return Some(Outcome::Error(RequestError {
                        code: ErrorCode::InvalidSettings,
                        message: "line 1: unknown variant".to_owned(),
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
    let _ = world.config_path();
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
                    }));
                }
                match store.remove(name) {
                    Some(_) => Some(Outcome::Result(ResponseBody::SecretRemoved)),
                    None => Some(Outcome::Error(RequestError {
                        code: ErrorCode::UnknownSecret,
                        message: "there is no such secret".to_owned(),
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

    // Interrupting the hidden prompt with SIGINT restores terminal echo.
    let mut pty = Pty::spawn(world.command(&["secret", "set", "interrupted"]), false);
    pty.wait_until_shown("Secret value for 'interrupted':");
    assert!(
        wait_for(|| (!pty.is_cooked()).then_some(())).is_some(),
        "echo was never disabled"
    );
    pty.interrupt();
    let status = pty.wait();
    assert!(!status.success());
    assert!(pty.is_cooked());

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
