//! The `stead needs` commands as processes, against a scripted fake Steady.

mod common;

use std::process::{Command, Output};

use common::{FakeSteady, Scratch};
use serde_json::{Value, json};
use stead_cli::build;
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::thread_log::{
    ApprovalOptionId, ChoiceId, Entry, HarnessRequestId, PromptAnswer, PromptId, ThreadId,
};

const THREAD: &str = "01KCRT00000000000000000001";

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

    fn stead(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_stead"))
            .args(args)
            .env("STEAD_HOME", self.scratch.home())
            .env_remove("STEAD_THREAD")
            .env_remove("STEAD_PROJECT")
            .current_dir(&self.scratch.root)
            .output()
            .unwrap()
    }

    fn bodies(&self) -> Vec<RequestBody> {
        self.steady
            .requests()
            .into_iter()
            .map(|req| req.body)
            .collect()
    }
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
    serde_json::from_str(&stdout(output)).unwrap()
}

fn question_entry(id: &str, request_id: &str, free_text: bool) -> Entry {
    serde_json::from_value(json!({
        "seq": 1,
        "timestamp": "2026-12-24T10:00:00.000Z",
        "body": {
            "type": "create",
            "item": {
                "id": id,
                "session_index": 0,
                "origin": "live",
                "type": "question",
                "request_id": request_id,
                "prompts": [{
                    "id": "p1",
                    "text": "Which db?",
                    "choices": [{ "id": "sqlite", "label": "SQLite" }],
                    "multi_select": false,
                    "free_text": free_text,
                    "required": true,
                }],
            }
        }
    }))
    .unwrap()
}

#[test]
fn list_and_answer_approvals_questions_and_reject_unsupported_items() {
    let world = World::new("needs-cli");
    world.steady.upsert_index_record(
        "needs_you",
        "item-approval",
        json!({
            "kind": "approval",
            "title": "Run cargo test",
            "thread_id": THREAD,
            "request_id": "req-a",
            "created_at": "2026-12-24T10:00:00.000Z",
        }),
    );
    world.steady.upsert_index_record(
        "needs_you",
        "item-question",
        json!({
            "kind": "question",
            "title": "Which db?",
            "thread_id": THREAD,
            "request_id": "req-q",
            "created_at": "2026-12-24T11:00:00.000Z",
        }),
    );
    world.steady.upsert_index_record(
        "needs_you",
        "item-settings",
        json!({
            "kind": "settings_error",
            "title": "steady.toml invalid",
            "created_at": "2026-12-24T09:00:00.000Z",
        }),
    );
    world.steady.append_thread_log(
        &ThreadId::new(THREAD),
        [question_entry("item-question", "req-q", true)],
    );

    world.steady.respond_with(|body, _| match body {
        RequestBody::ApprovalAnswer { .. } => Some(Outcome::Result(ResponseBody::ApprovalAnswered)),
        RequestBody::QuestionAnswer { .. } => Some(Outcome::Result(ResponseBody::QuestionAnswered)),
        _ => None,
    });

    let out = world.stead(&["needs", "list"]);
    assert_exit(&out, 0);
    assert_eq!(
        stdout(&out),
        format!(
            "item-settings  settings_error  -  steady.toml invalid\n\
             item-approval  approval  {THREAD}  Run cargo test\n\
             item-question  question  {THREAD}  Which db?\n"
        )
    );

    let out = world.stead(&["needs", "list", "--json"]);
    assert_exit(&out, 0);
    let items = json_of(&out);
    let ids: Vec<&str> = items
        .as_array()
        .unwrap()
        .iter()
        .map(|it| it["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["item-settings", "item-approval", "item-question"]);

    let out = world.stead(&["needs", "list", "--quiet"]);
    assert_exit(&out, 0);
    assert_eq!(
        stdout(&out),
        "item-settings\nitem-approval\nitem-question\n"
    );

    // Answer an approval with --reason.
    let out = world.stead(&[
        "needs",
        "answer",
        "item-approval",
        "allow_once",
        "--reason",
        "ok",
        "--json",
    ]);
    assert_exit(&out, 0);
    assert_eq!(
        json_of(&out),
        json!({
            "id": "item-approval",
            "thread_id": THREAD,
            "request_id": "req-a",
            "option_id": "allow_once",
        })
    );

    // Answer a question by choice id.
    let out = world.stead(&["needs", "answer", "item-question", "sqlite"]);
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "answered\n");

    // Answer a question with free text when choice does not match a listed option.
    let out = world.stead(&["needs", "answer", "item-question", "postgres"]);
    assert_exit(&out, 0);

    // Free-text answer cannot be combined with --reason.
    let out = world.stead(&[
        "needs",
        "answer",
        "item-question",
        "postgres",
        "--reason",
        "extra",
    ]);
    assert_exit(&out, 2);
    assert!(stderr(&out).contains("--reason"), "{}", stderr(&out));

    // Settings errors cannot be answered from the CLI.
    let out = world.stead(&["needs", "answer", "item-settings", "ok"]);
    assert_exit(&out, 2);
    assert!(stderr(&out).contains("settings_error"), "{}", stderr(&out));

    // Unknown id exits 2.
    let out = world.stead(&["needs", "answer", "nope", "ok"]);
    assert_exit(&out, 2);

    let sent: Vec<_> = world
        .bodies()
        .into_iter()
        .filter(|body| {
            matches!(
                body,
                RequestBody::ApprovalAnswer { .. } | RequestBody::QuestionAnswer { .. }
            )
        })
        .collect();
    assert_eq!(
        sent,
        [
            RequestBody::ApprovalAnswer {
                thread_id: ThreadId::new(THREAD),
                request_id: HarnessRequestId::new("req-a"),
                option_id: ApprovalOptionId::new("allow_once"),
                message: Some("ok".to_owned()),
            },
            RequestBody::QuestionAnswer {
                thread_id: ThreadId::new(THREAD),
                request_id: HarnessRequestId::new("req-q"),
                answers: vec![PromptAnswer {
                    prompt_id: PromptId::new("p1"),
                    choices: vec![ChoiceId::new("sqlite")],
                    other: None,
                }],
            },
            RequestBody::QuestionAnswer {
                thread_id: ThreadId::new(THREAD),
                request_id: HarnessRequestId::new("req-q"),
                answers: vec![PromptAnswer {
                    prompt_id: PromptId::new("p1"),
                    choices: Vec::new(),
                    other: Some("postgres".to_owned()),
                }],
            },
        ]
    );
}
