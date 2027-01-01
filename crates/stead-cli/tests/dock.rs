//! Docked questions, approval keys, and status banners above the composer, against a fake Steady.

mod common;

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::FakeSteady;
use common::open_thread::{
    CWD, Log, THREAD, a_thread, asked, assert_hides, assert_shows, click_on, control, create, find,
    finished, is_snapshot, patch, set_turn, started, text, type_text, user,
};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};
use stead_cli::app::{Launch, PopupPlace};
use stead_client::ClientEvent;
use stead_protocol::Timestamp;
use stead_protocol::harness::{HarnessBinary, HarnessInfo, HarnessProfileInfo};
use stead_protocol::layout::ThreadLayout;
use stead_protocol::open_items::OpenItemsRecord;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{
    ErrorCode, FileSearchMatch, Outcome, RequestBody, RequestError, ResponseBody,
};
use stead_protocol::stream::Stream;
use stead_protocol::terminal::TerminalId;
use stead_protocol::thread::{ThreadOptions, ThreadQueue, UsageLimitResume};
use stead_protocol::thread_log::{
    ApprovalOptionId, ChoiceId, HarnessRequestId, ItemId, PromptAnswer, PromptId, ThreadId,
};

type Driver = AppDriver<SteadTui>;

fn alt(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::ALT)
}

fn is_index_change(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::EnvironmentIndexChange { .. })
}

fn wait_for_outcome(driver: &mut Driver, matches: impl Fn(&Outcome) -> bool) {
    driver.wait_for(|event| match event {
        ClientEvent::Response { outcome, .. } => matches(outcome),
        _ => false,
    });
}

fn put_thread(steady: &FakeSteady, extra: Value) {
    let mut record = json!({
        "cwd": CWD,
        "title": "Fix the build",
        "profile": "claude",
        "harness": "claude",
        "state": "idle",
        "project_id": "stead",
        "capabilities": ["steer", "withdraw_steer", "reports_steer_read"],
        "updated_at": "2026-12-24T11:00:00.000Z",
    });
    if let Some(obj) = extra.as_object() {
        record.as_object_mut().unwrap().extend(obj.clone());
    }
    steady.upsert_index_record("thread", THREAD, record);
}

fn put_queue(steady: &FakeSteady, items: &[(&str, &str)]) {
    let queue: ThreadQueue = serde_json::from_value(json!({
        "messages": items.iter().map(|(id, text)| json!({
            "id": id,
            "text": text,
            "attachments": [],
        })).collect::<Vec<_>>(),
    }))
    .unwrap();
    steady.upsert_index_record("thread_queue", THREAD, serde_json::to_value(queue).unwrap());
}

fn harnesses_fixture() -> Vec<HarnessInfo> {
    let found = HarnessBinary::Found {
        path: "/usr/local/bin/harness".to_owned(),
        version: Some("1.0.0".to_owned()),
        tested: true,
    };
    vec![
        HarnessInfo {
            id: "claude".to_owned(),
            name: "Claude Code".to_owned(),
            binary: found.clone(),
            tested_versions: None,
            signs_in: true,
            profiles: vec![
                HarnessProfileInfo {
                    slug: "claude".to_owned(),
                    name: Some("Claude Personal".to_owned()),
                    configured: true,
                    enabled: true,
                    binary: found.clone(),
                    instructions: None,
                    continuation_key: Some("claude:/home/me/.claude".to_owned()),
                    billing_account: Some("claude:/home/me/.claude".to_owned()),
                },
                HarnessProfileInfo {
                    slug: "claude-disabled".to_owned(),
                    name: Some("Disabled Profile".to_owned()),
                    configured: true,
                    enabled: false,
                    binary: found.clone(),
                    instructions: None,
                    continuation_key: Some("claude:/home/me/.claude".to_owned()),
                    billing_account: Some("claude:/home/me/.claude".to_owned()),
                },
            ],
        },
        HarnessInfo {
            id: "codex".to_owned(),
            name: "Codex".to_owned(),
            binary: found.clone(),
            tested_versions: None,
            signs_in: true,
            profiles: vec![HarnessProfileInfo {
                slug: "codex".to_owned(),
                name: Some("Codex Work".to_owned()),
                configured: true,
                enabled: true,
                binary: found,
                instructions: None,
                continuation_key: Some("codex:/home/me/.codex".to_owned()),
                billing_account: Some("codex:/home/me/.codex".to_owned()),
            }],
        },
    ]
}

fn accept_dock_requests(steady: &FakeSteady) {
    let harnesses = harnesses_fixture();
    let resume_at: Timestamp = "2026-12-24T13:30:00.000Z".parse().unwrap();
    steady.respond_with(move |body, _| {
        let result = match body {
            RequestBody::QuestionAnswer { .. } => ResponseBody::QuestionAnswered,
            RequestBody::QuestionDismiss { .. } => ResponseBody::QuestionDismissed,
            RequestBody::ApprovalAnswer { .. } => ResponseBody::ApprovalAnswered,
            RequestBody::ThreadResumeNow { .. } => ResponseBody::ThreadResumed,
            RequestBody::ThreadResumeAtReset { .. } => {
                ResponseBody::ThreadResumeScheduled { resume_at }
            }
            RequestBody::ThreadSetupRetry { .. } => ResponseBody::ThreadSetupRetried,
            RequestBody::ThreadSetupContinue { .. } => ResponseBody::ThreadSetupContinued,
            RequestBody::ThreadSetOptions { .. } => ResponseBody::ThreadOptionsSet {
                thread: Box::new(a_thread(THREAD, CWD, Some("Fix the build"))),
            },
            RequestBody::HarnessList => ResponseBody::HarnessList {
                harnesses: harnesses.clone(),
            },
            RequestBody::FileSearch { .. } => ResponseBody::FileSearchResults {
                matches: vec![
                    FileSearchMatch {
                        path: "src/main.rs".to_owned(),
                        score: 100,
                    },
                    FileSearchMatch {
                        path: "src/lib.rs".to_owned(),
                        score: 50,
                    },
                ],
                truncated: false,
            },
            RequestBody::ThreadQueueEdit { .. } => ResponseBody::ThreadQueueEdited,
            RequestBody::ThreadSend { .. } => ResponseBody::ThreadSent {
                item_id: ItemId::new("sent"),
                queued: false,
            },
            RequestBody::ThreadSetDraft { .. } => ResponseBody::ThreadDraftSet,
            _ => return None,
        };
        Some(Outcome::Result(result))
    });
}

fn open<'a>(steady: &'a FakeSteady, extra: Value) -> (Driver, Log<'a>) {
    let project = json!({ "path": CWD, "title": "stead" });
    steady.upsert_index_record("project", "stead", project);
    put_thread(steady, extra);
    let mut log = Log::new(steady);
    log.append([user("m1", "Fix the build"), started(), set_turn("m1")]);
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    driver.tick_at(0);
    (driver, log)
}

fn open_idle<'a>(steady: &'a FakeSteady, extra: Value, entries: Vec<Value>) -> (Driver, Log<'a>) {
    let project = json!({ "path": CWD, "title": "stead" });
    steady.upsert_index_record("project", "stead", project);
    put_thread(steady, extra);
    let mut log = Log::new(steady);
    log.append(entries);
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    driver.tick_at(0);
    (driver, log)
}

fn resolve_item(id: &str, answer: Value) -> Value {
    patch(
        id,
        json!({
            "type": "resolve",
            "resolution": { "answer": answer },
        }),
    )
}

#[test]
fn single_question_docks_and_digit_selects_without_sending_until_enter() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    let question = json!({
        "type": "question",
        "request_id": "req-1",
        "prompts": [{
            "id": "p1",
            "header": "Database",
            "text": "Which database?",
            "choices": [
                { "id": "sqlite", "label": "SQLite" },
                { "id": "pg", "label": "Postgres" }
            ],
            "multi_select": false,
            "free_text": true,
            "required": true,
        }],
    });
    log.stream(&mut driver, [create("q1", question)]);

    assert_shows(&driver, "Database");
    assert_shows(&driver, "Which database?");
    assert_shows(&driver, "1 ○ SQLite");
    assert_shows(&driver, "2 ○ Postgres");

    // Pressing `2` selects choice 2 without sending.
    driver.key(KeyCode::Char('2'));
    assert!(
        !asked(&steady)
            .iter()
            .any(|b| matches!(b, RequestBody::QuestionAnswer { .. })),
        "digit must not send: {:?}",
        asked(&steady)
    );
    assert_shows(&driver, "● Postgres");

    // Enter sends the selected choice.
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|b| matches!(b, RequestBody::QuestionAnswer { .. }));
    let sent = asked(&steady)
        .into_iter()
        .find(|b| matches!(b, RequestBody::QuestionAnswer { .. }))
        .unwrap();
    assert_eq!(
        sent,
        RequestBody::QuestionAnswer {
            thread_id: ThreadId::new(THREAD),
            request_id: HarnessRequestId::new("req-1"),
            answers: vec![PromptAnswer {
                prompt_id: PromptId::new("p1"),
                choices: vec![ChoiceId::new("pg")],
                other: None,
            }],
        }
    );
    wait_for_outcome(&mut driver, |o| {
        matches!(o, Outcome::Result(ResponseBody::QuestionAnswered))
    });
    assert_hides(&driver, "── Question · Database");
}

#[test]
fn multi_prompt_flow_back_and_submit_together() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    let question = json!({
        "type": "question",
        "request_id": "req-multi",
        "prompts": [
            {
                "id": "p1",
                "header": "Storage",
                "text": "Which stores should we support?",
                "choices": [
                    {
                        "id": "sqlite",
                        "label": "SQLite",
                        "description": "Zero setup, bundled in-process",
                        "preview": "```sql\nPRAGMA journal_mode = WAL;\n```",
                    },
                    {
                        "id": "pg",
                        "label": "Postgres",
                        "description": "Full concurrent server",
                    },
                    {
                        "id": "mysql",
                        "label": "MySQL",
                    },
                ],
                "multi_select": true,
                "free_text": false,
                "required": true,
                "min_choices": 1,
                "max_choices": 2,
            },
            {
                "id": "p2",
                "header": "Retries",
                "text": "How many retries on transient errors?",
                "choices": [
                    { "id": "one", "label": "1 retry" },
                    { "id": "two", "label": "2 retries" },
                    { "id": "five", "label": "5 retries" },
                ],
                "multi_select": false,
                "free_text": true,
                "required": true,
            },
            {
                "id": "p3",
                "header": "Mode",
                "text": "Pick the default run mode.",
                "choices": [
                    { "id": "fast", "label": "Fast", "description": "Skip slow checks" },
                    { "id": "full", "label": "Full", "description": "Run everything" },
                ],
                "multi_select": false,
                "free_text": false,
                "required": true,
                "default": { "type": "choices", "choices": ["fast"] },
            },
        ],
    });
    log.stream(&mut driver, [create("q1", question)]);

    // Prompt 1: multi-select toggles `1` and `2`, toggling `1` off and back on, showing preview.
    assert_shows(&driver, "Storage · 1 of 3");
    driver.key(KeyCode::Char('2'));
    driver.key(KeyCode::Char('1'));
    assert_shows(&driver, "☑ SQLite");
    assert_shows(&driver, "☑ Postgres");
    assert_shows(&driver, "Zero setup, bundled in-process");
    assert_shows(&driver, "PRAGMA journal_mode = WAL;");
    assert_app_snapshots!(driver, "question_multi_preview");

    // Toggle 1 off and back on to prove multi-select toggle works in both directions.
    driver.key(KeyCode::Char('1'));
    assert_shows(&driver, "☐ SQLite");
    driver.key(KeyCode::Char('1'));
    assert_shows(&driver, "☑ SQLite");

    // Enter confirms prompt 1 and moves to 2 of 3 without sending.
    driver.key(KeyCode::Enter);
    assert!(
        !asked(&steady)
            .iter()
            .any(|b| matches!(b, RequestBody::QuestionAnswer { .. }))
    );
    assert_shows(&driver, "Retries · 2 of 3");

    // Pressing `3` selects choice 3, then Backspace reverts it cleanly.
    driver.key(KeyCode::Char('3'));
    assert_shows(&driver, "● 5 retries");
    driver.key(KeyCode::Backspace);
    assert_shows(&driver, "○ 5 retries");

    // Typing `3 retries` starts with digit `3` (selecting choice 3) and turns into text on space.
    type_text(&mut driver, "3 retries");
    assert_shows(&driver, "3 retries");
    assert_shows(&driver, "○ 5 retries");
    assert_app_snapshots!(driver, "question_step_two");

    // Going back via A-Left preserves step 1's selections and step 2's text.
    driver.key(alt(KeyCode::Left));
    assert_shows(&driver, "Storage · 1 of 3");
    assert_shows(&driver, "☑ SQLite");
    assert_shows(&driver, "☑ Postgres");

    // Forward again restores "3 retries", and clicking `← back` also goes back.
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Retries · 2 of 3");
    assert_shows(&driver, "3 retries");
    click_on(&mut driver, "← back");
    assert_shows(&driver, "Storage · 1 of 3");

    // Advance through step 1 -> step 2 -> step 3.
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Mode · 3 of 3");
    // Step 3's default choice is pre-selected with its description shown.
    assert_shows(&driver, "● Fast");
    assert_shows(&driver, "Skip slow checks");

    // Left on choices-only prompt goes back to step 2; prefix Backspace also goes back.
    driver.key(KeyCode::Left);
    assert_shows(&driver, "Retries · 2 of 3");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Mode · 3 of 3");
    driver.key(control(' '));
    driver.key(KeyCode::Backspace);
    assert_shows(&driver, "Retries · 2 of 3");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Mode · 3 of 3");

    // Enter on the last prompt sends all three answers together.
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|b| matches!(b, RequestBody::QuestionAnswer { .. }));
    let sent = asked(&steady)
        .into_iter()
        .find(|b| matches!(b, RequestBody::QuestionAnswer { .. }))
        .unwrap();
    assert_eq!(
        sent,
        RequestBody::QuestionAnswer {
            thread_id: ThreadId::new(THREAD),
            request_id: HarnessRequestId::new("req-multi"),
            answers: vec![
                PromptAnswer {
                    prompt_id: PromptId::new("p1"),
                    choices: vec![ChoiceId::new("sqlite"), ChoiceId::new("pg")],
                    other: None,
                },
                PromptAnswer {
                    prompt_id: PromptId::new("p2"),
                    choices: Vec::new(),
                    other: Some("3 retries".to_owned()),
                },
                PromptAnswer {
                    prompt_id: PromptId::new("p3"),
                    choices: vec![ChoiceId::new("fast")],
                    other: None,
                },
            ],
        }
    );
}

#[test]
fn text_default_prefills_multiline_editor_and_sanitizes_untrusted_text() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    // Mirrors a pi extension editor dialog: multi-line PromptDefault::Text, plus ANSI escapes and
    // empty strings that must be sanitized / treated as absent.
    let question = json!({
        "type": "question",
        "request_id": "req-pi",
        "prompts": [
            {
                "id": "ed",
                "header": "\x1b[31mCommit\x1b[0m",
                "text": "\x1b[1mEdit the summary\x1b[0m",
                "choices": [],
                "multi_select": false,
                "free_text": true,
                "required": true,
                "default": { "type": "text", "text": "feat: add dock\n\x1b[32mCloses #488\x1b[0m" },
            },
            {
                "id": "opt",
                "header": "",
                "text": "Pick one",
                "choices": [
                    {
                        "id": "a",
                        "label": "\x1b[33mAlpha\x1b[0m",
                        "description": "",
                        "preview": "",
                    }
                ],
                "multi_select": false,
                "free_text": false,
                "required": true,
                "default": { "type": "choices", "choices": ["a"] },
            },
        ],
    });
    log.stream(&mut driver, [create("q1", question)]);

    assert_shows(&driver, "Commit · 1 of 2");
    assert_shows(&driver, "Edit the summary");
    assert_shows(&driver, "feat: add dock");
    assert_shows(&driver, "Closes #488");
    assert_hides(&driver, "\x1b[");
    assert_app_snapshots!(driver, "question_text_default");

    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Question · 2 of 2");
    assert_shows(&driver, "● Alpha");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|b| matches!(b, RequestBody::QuestionAnswer { .. }));
    let sent = asked(&steady)
        .into_iter()
        .find(|b| matches!(b, RequestBody::QuestionAnswer { .. }))
        .unwrap();
    assert_eq!(
        sent,
        RequestBody::QuestionAnswer {
            thread_id: ThreadId::new(THREAD),
            request_id: HarnessRequestId::new("req-pi"),
            answers: vec![
                PromptAnswer {
                    prompt_id: PromptId::new("ed"),
                    choices: Vec::new(),
                    other: Some("feat: add dock\nCloses #488".to_owned()),
                },
                PromptAnswer {
                    prompt_id: PromptId::new("opt"),
                    choices: vec![ChoiceId::new("a")],
                    other: None,
                },
            ],
        }
    );
}

#[test]
fn question_preserves_thread_draft_untouched() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, mut log) = open(&steady, json!({ "state": "idle" }));
    type_text(&mut driver, "my unsent draft");
    assert_shows(&driver, "my unsent draft");

    let question = json!({
        "type": "question",
        "request_id": "req-draft",
        "prompts": [{
            "id": "p1",
            "text": "Quick note?",
            "choices": [],
            "multi_select": false,
            "free_text": true,
            "required": true,
        }],
    });
    log.stream(&mut driver, [create("q1", question)]);
    assert_hides(&driver, "my unsent draft");

    type_text(&mut driver, "use strict mode");
    driver.key(KeyCode::Enter);
    wait_for_outcome(&mut driver, |o| {
        matches!(o, Outcome::Result(ResponseBody::QuestionAnswered))
    });

    // Once the question settles, the Thread's Draft is right back where it was.
    assert_shows(&driver, "my unsent draft");
    assert!(
        !asked(&steady).iter().any(|b| matches!(
            b,
            RequestBody::ThreadSetDraft { text: Some(text), .. } if text.contains("use strict mode")
        )),
        "question answer leaked into thread draft: {:?}",
        asked(&steady)
    );
}

#[test]
fn skip_optional_question_refuses_required_and_dismisses_request() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    let question = json!({
        "type": "question",
        "request_id": "req-skip",
        "prompts": [
            {
                "id": "p1",
                "text": "Required step",
                "choices": [{ "id": "yes", "label": "Yes" }],
                "multi_select": false,
                "free_text": false,
                "required": true,
            },
            {
                "id": "p2",
                "text": "Optional step",
                "choices": [{ "id": "extra", "label": "Extra" }],
                "multi_select": false,
                "free_text": true,
                "required": false,
                "default": { "type": "choices", "choices": ["extra"] },
            },
        ],
    });
    log.stream(&mut driver, [create("q1", question)]);

    // Tab on a required prompt refuses to skip and shows an error.
    driver.key(KeyCode::Tab);
    assert_shows(&driver, "required and cannot be skipped");
    assert_shows(&driver, "1 of 2");

    // Answer prompt 1, move to prompt 2 (which has a default), and skip it with Tab.
    driver.key(KeyCode::Char('1'));
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "2 of 2");
    assert_shows(&driver, "Tab skip");
    driver.key(KeyCode::Tab);

    steady.wait_for_request(|b| matches!(b, RequestBody::QuestionAnswer { .. }));
    let sent = asked(&steady)
        .into_iter()
        .find(|b| matches!(b, RequestBody::QuestionAnswer { .. }))
        .unwrap();
    assert_eq!(
        sent,
        RequestBody::QuestionAnswer {
            thread_id: ThreadId::new(THREAD),
            request_id: HarnessRequestId::new("req-skip"),
            answers: vec![
                PromptAnswer {
                    prompt_id: PromptId::new("p1"),
                    choices: vec![ChoiceId::new("yes")],
                    other: None,
                },
                // Skipped prompt sends empty choices and no text, even though it had a default.
                PromptAnswer {
                    prompt_id: PromptId::new("p2"),
                    choices: Vec::new(),
                    other: None,
                },
            ],
        }
    );
    wait_for_outcome(&mut driver, |o| {
        matches!(o, Outcome::Result(ResponseBody::QuestionAnswered))
    });

    // A second question is dismissed via C-g so the owner can reply in the Thread.
    let q2 = json!({
        "type": "question",
        "request_id": "req-dismiss",
        "prompts": [{
            "id": "p1",
            "text": "Continue?",
            "choices": [{ "id": "ok", "label": "OK" }],
            "multi_select": false,
            "free_text": false,
            "required": true,
        }],
    });
    log.stream(&mut driver, [create("q2", q2)]);
    assert_shows(&driver, "Continue?");
    driver.key(control('g'));
    steady.wait_for_request(|b| matches!(b, RequestBody::QuestionDismiss { .. }));
    assert!(asked(&steady).contains(&RequestBody::QuestionDismiss {
        thread_id: ThreadId::new(THREAD),
        request_id: HarnessRequestId::new("req-dismiss"),
    }));
    wait_for_outcome(&mut driver, |o| {
        matches!(o, Outcome::Result(ResponseBody::QuestionDismissed))
    });
    assert_shows(&driver, "Dismissed the question; reply in the Thread");
    assert_hides(&driver, "C-g dismiss");
}

#[test]
fn refused_answer_shows_error_and_keeps_entered_values() {
    let steady = FakeSteady::new();
    let reject_first = std::sync::atomic::AtomicBool::new(true);
    steady.respond_with(move |body, _| match body {
        RequestBody::QuestionAnswer { .. } => {
            if reject_first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                Some(Outcome::Error(RequestError {
                    code: ErrorCode::InvalidAnswer,
                    message: "Expected a valid branch name".to_owned(),
                    details: None,
                }))
            } else {
                Some(Outcome::Result(ResponseBody::QuestionAnswered))
            }
        }
        RequestBody::ThreadSetDraft { .. } => Some(Outcome::Result(ResponseBody::ThreadDraftSet)),
        _ => None,
    });

    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    let question = json!({
        "type": "question",
        "request_id": "req-refuse",
        "prompts": [
            {
                "id": "p1",
                "header": "Target",
                "text": "Which remote?",
                "choices": [
                    { "id": "origin", "label": "origin" },
                    { "id": "upstream", "label": "upstream" },
                ],
                "multi_select": false,
                "free_text": false,
                "required": true,
            },
            {
                "id": "p2",
                "header": "Branch",
                "text": "Branch name?",
                "choices": [],
                "multi_select": false,
                "free_text": true,
                "required": true,
            },
        ],
    });
    log.stream(&mut driver, [create("q1", question)]);

    driver.key(KeyCode::Char('2'));
    driver.key(KeyCode::Enter);
    type_text(&mut driver, "bad branch");
    driver.key(KeyCode::Enter);
    wait_for_outcome(&mut driver, |o| {
        matches!(
            o,
            Outcome::Error(RequestError {
                code: ErrorCode::InvalidAnswer,
                ..
            })
        )
    });

    // Error shows in the dock and entered values stay intact across prompts.
    assert_shows(&driver, "Expected a valid branch name");
    assert_shows(&driver, "bad branch");
    assert_app_snapshots!(driver, "question_refused_error");

    driver.key(alt(KeyCode::Left));
    assert_shows(&driver, "● upstream");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "bad branch");

    // Fix the text and resubmit cleanly.
    driver.key(control('u'));
    type_text(&mut driver, "release/v1");
    driver.key(KeyCode::Enter);
    wait_for_outcome(&mut driver, |o| {
        matches!(o, Outcome::Result(ResponseBody::QuestionAnswered))
    });
    assert_hides(&driver, "Expected a valid branch name");
    let answers: Vec<_> = asked(&steady)
        .into_iter()
        .filter(|b| matches!(b, RequestBody::QuestionAnswer { .. }))
        .collect();
    assert_eq!(answers.len(), 2);
    assert_eq!(
        answers[1],
        RequestBody::QuestionAnswer {
            thread_id: ThreadId::new(THREAD),
            request_id: HarnessRequestId::new("req-refuse"),
            answers: vec![
                PromptAnswer {
                    prompt_id: PromptId::new("p1"),
                    choices: vec![ChoiceId::new("upstream")],
                    other: None,
                },
                PromptAnswer {
                    prompt_id: PromptId::new("p2"),
                    choices: Vec::new(),
                    other: Some("release/v1".to_owned()),
                },
            ],
        }
    );
}

#[test]
fn at_file_search_and_pasted_path_insert_text_without_attachments() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    let question = json!({
        "type": "question",
        "request_id": "req-files",
        "prompts": [{
            "id": "p1",
            "header": "Entry",
            "text": "Which file should we start from?",
            "choices": [{ "id": "auto", "label": "Auto-detect" }],
            "multi_select": false,
            "free_text": true,
            "required": true,
        }],
    });
    log.stream(&mut driver, [create("q1", question)]);

    // `/` does not open the command popover while answering a question.
    driver.key(KeyCode::Char('/'));
    assert_hides(&driver, "/new");
    driver.key(KeyCode::Backspace);

    // `@main` queries FileSearch and Tab inserts `@src/main.rs ` as text into the answer.
    type_text(&mut driver, "@main");
    loop {
        wait_for_outcome(&mut driver, |o| {
            matches!(o, Outcome::Result(ResponseBody::FileSearchResults { .. }))
        });
        if driver.screen().contains("src/main.rs") {
            break;
        }
    }
    assert_shows(&driver, "src/main.rs");
    driver.key(KeyCode::Tab);

    // Pasting a path inserts text directly into the answer.
    driver.paste("/work/stead/Cargo.toml");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|b| matches!(b, RequestBody::QuestionAnswer { .. }));
    let sent = asked(&steady)
        .into_iter()
        .find(|b| matches!(b, RequestBody::QuestionAnswer { .. }))
        .unwrap();
    assert_eq!(
        sent,
        RequestBody::QuestionAnswer {
            thread_id: ThreadId::new(THREAD),
            request_id: HarnessRequestId::new("req-files"),
            answers: vec![PromptAnswer {
                prompt_id: PromptId::new("p1"),
                choices: Vec::new(),
                other: Some("@src/main.rs /work/stead/Cargo.toml".to_owned()),
            }],
        }
    );
    assert!(
        !asked(&steady)
            .iter()
            .any(|b| matches!(b, RequestBody::AttachmentUpload { .. })),
        "real attachments on answers are L1"
    );
    wait_for_outcome(&mut driver, |o| {
        matches!(o, Outcome::Result(ResponseBody::QuestionAnswered))
    });

    // Choices-only prompt refuses pasted text with a clear notice.
    let choices_only = json!({
        "type": "question",
        "request_id": "req-only",
        "prompts": [{
            "id": "p1",
            "text": "Pick one only",
            "choices": [{ "id": "a", "label": "Alpha" }],
            "multi_select": false,
            "free_text": false,
            "required": true,
        }],
    });
    log.stream(&mut driver, [create("q2", choices_only)]);
    driver.paste("/tmp/file.txt");
    assert_shows(&driver, "This question only accepts the listed choices");
}

#[test]
fn dock_sits_between_pending_messages_and_composer_and_respects_pending_edit() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    put_queue(&steady, &[("q-msg-1", "also update the changelog")]);
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    let question = json!({
        "type": "question",
        "request_id": "req-layout",
        "prompts": [{
            "id": "p1",
            "header": "Database",
            "text": "Which database?",
            "choices": [
                { "id": "sqlite", "label": "SQLite" },
                { "id": "pg", "label": "Postgres" },
            ],
            "multi_select": false,
            "free_text": true,
            "required": true,
        }],
    });
    log.stream(&mut driver, [create("q1", question)]);

    // Vertical order: Pending row < dock < composer border.
    let pending_y = find(&driver, "also update the changelog").y;
    let dock_y = find(&driver, "── Question · Database").y;
    let border_y = find(&driver, "Other · 1-2 select").y;
    assert!(
        pending_y < dock_y && dock_y < border_y,
        "expected pending ({pending_y}) < dock ({dock_y}) < border ({border_y})\n{}",
        driver.screen()
    );
    assert_app_snapshots!(driver, "pending_and_dock");

    // Editing a Pending message takes digits and Enter instead of the docked question.
    driver.key(alt(KeyCode::Up));
    assert_shows(&driver, "editing · Enter saves");
    driver.key(KeyCode::Char(' '));
    driver.key(KeyCode::Char('1'));
    assert_shows(&driver, "also update the changelog 1");
    assert_hides(&driver, "● SQLite");

    driver.key(KeyCode::Enter);
    steady.wait_for_request(|b| matches!(b, RequestBody::ThreadQueueEdit { .. }));
    assert!(
        !asked(&steady)
            .iter()
            .any(|b| matches!(b, RequestBody::QuestionAnswer { .. })),
        "Enter while editing Pending message must not answer docked question"
    );
}

#[test]
fn question_works_when_focused_on_conversation_after_needs_you_jump() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    let question = json!({
        "type": "question",
        "request_id": "req-conv",
        "prompts": [{
            "id": "p1",
            "text": "Which region?",
            "choices": [
                { "id": "us", "label": "US" },
                { "id": "eu", "label": "EU" },
            ],
            "multi_select": false,
            "free_text": false,
            "required": true,
        }],
    });
    log.stream(&mut driver, [create("q1", question)]);

    // Move focus to Conversation (as jumping from Needs you does).
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('2'));
    assert_shows(&driver, "● EU");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|b| matches!(b, RequestBody::QuestionAnswer { .. }));
    assert!(asked(&steady).contains(&RequestBody::QuestionAnswer {
        thread_id: ThreadId::new(THREAD),
        request_id: HarnessRequestId::new("req-conv"),
        answers: vec![PromptAnswer {
            prompt_id: PromptId::new("p1"),
            choices: vec![ChoiceId::new("eu")],
            other: None,
        }],
    }));
}

#[test]
fn approval_keys_target_focused_or_oldest_and_respect_always_allow() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    put_queue(&steady, &[("pm1", "follow up")]);
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));

    let a1 = json!({
        "type": "approval_request",
        "request_id": "apr-1",
        "tool_name": "Bash",
        "tool_kind": "command",
        "input": { "command": "cargo test" },
        "title": "Run tests",
        "can_always_allow": false,
        "options": [
            { "id": "ok-1", "label": "Approve", "kind": "allow_once" },
            { "id": "no-1", "label": "Deny", "kind": "deny_once" },
        ],
    });
    let a2 = json!({
        "type": "approval_request",
        "request_id": "apr-2",
        "tool_name": "Bash",
        "tool_kind": "command",
        "input": { "command": "git push" },
        "title": "Push branch",
        "reason": "Publish the fix to origin",
        "can_always_allow": true,
        "options": [
            { "id": "ok-2", "label": "Approve", "kind": "allow_once" },
            { "id": "always-2", "label": "Always allow", "kind": "allow_always" },
            { "id": "no-2", "label": "Deny", "kind": "deny_once" },
        ],
    });
    let a3 = json!({
        "type": "approval_request",
        "request_id": "apr-3",
        "tool_name": "Bash",
        "tool_kind": "command",
        "input": { "command": "rm -rf target" },
        "title": "Clean target",
        "can_always_allow": false,
    });
    log.stream(
        &mut driver,
        [create("a1", a1), create("a2", a2), create("a3", a3)],
    );

    // In INSERT mode, y/Y/n type into the composer instead of answering approvals.
    type_text(&mut driver, "yYn");
    assert_shows(&driver, "yYn");
    driver.key(control('u'));
    assert!(
        !asked(&steady)
            .iter()
            .any(|b| matches!(b, RequestBody::ApprovalAnswer { .. }))
    );

    // In NORMAL mode, `Y` targets the oldest approval (a1), which does NOT offer Always allow.
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('Y'));
    assert_shows(&driver, "Always allow isn't offered for this approval");
    assert!(
        !asked(&steady)
            .iter()
            .any(|b| matches!(b, RequestBody::ApprovalAnswer { .. }))
    );

    // Focus Conversation and put cursor on a2: `Y` answers the focused approval a2!
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('k'));
    assert_shows(&driver, "Publish the fix to origin");
    assert_app_snapshots!(driver, "approvals_focused");
    driver.key(KeyCode::Char('Y'));
    steady.wait_for_request(|b| {
        matches!(
            b,
            RequestBody::ApprovalAnswer { request_id, .. } if request_id.as_str() == "apr-2"
        )
    });
    assert!(asked(&steady).contains(&RequestBody::ApprovalAnswer {
        thread_id: ThreadId::new(THREAD),
        request_id: HarnessRequestId::new("apr-2"),
        option_id: ApprovalOptionId::new("always-2"),
        message: None,
    }));
    wait_for_outcome(&mut driver, |o| {
        matches!(o, Outcome::Result(ResponseBody::ApprovalAnswered))
    });
    log.stream(
        &mut driver,
        [resolve_item("a2", json!({ "decision": "allow_always" }))],
    );

    // In Pending focus (`Q`), `y` approves the oldest remaining open approval (a1).
    driver.key(KeyCode::Char('i'));
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('Q'));
    driver.key(KeyCode::Char('y'));
    steady.wait_for_request(|b| {
        matches!(
            b,
            RequestBody::ApprovalAnswer { request_id, .. } if request_id.as_str() == "apr-1"
        )
    });
    assert!(asked(&steady).contains(&RequestBody::ApprovalAnswer {
        thread_id: ThreadId::new(THREAD),
        request_id: HarnessRequestId::new("apr-1"),
        option_id: ApprovalOptionId::new("ok-1"),
        message: None,
    }));
    wait_for_outcome(&mut driver, |o| {
        matches!(o, Outcome::Result(ResponseBody::ApprovalAnswered))
    });
    log.stream(
        &mut driver,
        [resolve_item("a1", json!({ "decision": "allow_once" }))],
    );

    // Clicking `n Deny` on a3 denies it.
    click_on(&mut driver, "n Deny");
    steady.wait_for_request(|b| {
        matches!(
            b,
            RequestBody::ApprovalAnswer { request_id, .. } if request_id.as_str() == "apr-3"
        )
    });
    assert!(asked(&steady).contains(&RequestBody::ApprovalAnswer {
        thread_id: ThreadId::new(THREAD),
        request_id: HarnessRequestId::new("apr-3"),
        option_id: ApprovalOptionId::new("deny"),
        message: None,
    }));
    wait_for_outcome(&mut driver, |o| {
        matches!(o, Outcome::Result(ResponseBody::ApprovalAnswered))
    });
    log.stream(
        &mut driver,
        [resolve_item("a3", json!({ "decision": "deny" }))],
    );

    // With no open approvals left, `y` in Conversation reverts to CopyItem.
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('y'));
    assert!(!driver.app().copied.borrow().is_empty());
}

#[test]
fn usage_limit_banner_states_and_recovery_actions() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, _log) = open_idle(
        &steady,
        json!({
            "state": "waiting_for_reset",
            "resets_at": "2026-12-24T13:30:00.000Z",
        }),
        vec![
            user("m1", "Fix the build"),
            started(),
            set_turn("m1"),
            finished("f1", json!({ "type": "failed" })),
        ],
    );

    // 1. Initial usage-limit state with known reset time offers all 3 actions.
    assert_shows(&driver, "Usage limit");
    assert_shows(&driver, "13:30 (in 1h 30m)");
    assert_shows(&driver, "[1] Resume now");
    assert_shows(&driver, "[2] Resume at reset");
    assert_shows(&driver, "[3] Switch profile");
    assert_app_snapshots!(driver, "banner_usage_limit");

    // 2. Pressing `2` in NORMAL schedules resume at reset.
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('2'));
    steady.wait_for_request(|b| matches!(b, RequestBody::ThreadResumeAtReset { .. }));
    wait_for_outcome(&mut driver, |o| {
        matches!(
            o,
            Outcome::Result(ResponseBody::ThreadResumeScheduled { .. })
        )
    });
    assert_shows(&driver, "Scheduled to resume at 13:30");
    assert_hides(&driver, "Resume at reset");

    // 3. After a refused scheduled resume, index publishes retry 1 of 3.
    put_thread(
        &steady,
        json!({
            "state": "waiting_for_reset",
            "resets_at": "2026-12-24T13:30:00.000Z",
            "usage_limit_resume": serde_json::to_value(UsageLimitResume::Scheduled {
                resume_at: "2026-12-24T13:32:00.000Z".parse().unwrap(),
                retry: 1,
            })
            .unwrap(),
        }),
    );
    driver.wait_for(is_index_change);
    assert_shows(&driver, "Resume refused · retry 1 of 3 at 13:32");
    assert_app_snapshots!(driver, "banner_usage_limit_retry");

    // 4. Once retries run out, banner reports refusal and omits Resume at reset.
    put_thread(
        &steady,
        json!({
            "state": "waiting_for_reset",
            "resets_at": "2026-12-24T13:30:00.000Z",
            "usage_limit_resume": serde_json::to_value(UsageLimitResume::Refused).unwrap(),
        }),
    );
    driver.wait_for(is_index_change);
    assert_shows(&driver, "Scheduled resume was refused after retries.");
    assert_shows(&driver, "[1] Resume now");
    assert_shows(&driver, "[2] Switch profile");
    assert_hides(&driver, "Resume at reset");
    assert_app_snapshots!(driver, "banner_usage_limit_refused");

    // 5. Clicking `[1] Resume now` sends ThreadResumeNow.
    click_on(&mut driver, "[1] Resume now");
    steady.wait_for_request(|b| matches!(b, RequestBody::ThreadResumeNow { .. }));
    wait_for_outcome(&mut driver, |o| {
        matches!(o, Outcome::Result(ResponseBody::ThreadResumed))
    });

    // 6. Pressing `2` opens Switch profile picker, lists enabled profiles, and sets profile.
    driver.key(KeyCode::Char('2'));
    steady.wait_for_request(|b| matches!(b, RequestBody::HarnessList));
    wait_for_outcome(&mut driver, |o| {
        matches!(o, Outcome::Result(ResponseBody::HarnessList { .. }))
    });
    assert_shows(&driver, "Switch profile");
    assert_shows(&driver, "Codex Work");
    assert_hides(&driver, "Disabled Profile");
    type_text(&mut driver, "codex");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|b| matches!(b, RequestBody::ThreadSetOptions { .. }));
    assert!(asked(&steady).contains(&RequestBody::ThreadSetOptions {
        thread_id: ThreadId::new(THREAD),
        options: ThreadOptions {
            profile: Some("codex".to_owned()),
            ..ThreadOptions::default()
        },
        on_background_work: None,
    }));
}

#[test]
fn setup_failed_banner_retry_continue_open_terminal_and_already_done() {
    let steady = FakeSteady::new();
    let fail_not_failed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fail_flag = std::sync::Arc::clone(&fail_not_failed);
    steady.respond_with(move |body, _| match body {
        RequestBody::ThreadSetupRetry { .. } => {
            if fail_flag.load(std::sync::atomic::Ordering::SeqCst) {
                Some(Outcome::Error(RequestError {
                    code: ErrorCode::SetupNotFailed,
                    message: "Setup is not failed".to_owned(),
                    details: None,
                }))
            } else {
                Some(Outcome::Result(ResponseBody::ThreadSetupRetried))
            }
        }
        RequestBody::ThreadSetupContinue { .. } => {
            Some(Outcome::Result(ResponseBody::ThreadSetupContinued))
        }
        _ => None,
    });

    // Add two setup Terminal Tabs; "Open setup Terminal" must open the LAST one (`t-setup-2`).
    let mut open_items = OpenItemsRecord::empty(ProjectId::new("stead"));
    let layout: ThreadLayout = serde_json::from_value(json!({
        "version": 1,
        "revision": 1,
        "conversation_pane": null,
        "tabs": [
            {
                "id": "t-setup-1",
                "kind": "terminal",
                "name": "setup",
                "root": { "pane": "term-setup-1" },
            },
            {
                "id": "t-setup-2",
                "kind": "terminal",
                "name": "setup",
                "root": { "pane": "term-setup-2" },
            },
        ],
    }))
    .unwrap();
    open_items.layouts.insert(ThreadId::new(THREAD), layout);
    steady.upsert_index_record(
        "open_items",
        "stead",
        serde_json::to_value(open_items).unwrap(),
    );

    let (mut driver, _log) = open_idle(&steady, json!({ "state": "setup_failed" }), Vec::new());

    assert_shows(&driver, "Worktree setup failed");
    assert_shows(&driver, "[1] Retry");
    assert_shows(&driver, "[2] Continue anyway");
    assert_shows(&driver, "[3] Open setup Terminal");
    assert_app_snapshots!(driver, "banner_setup_failed");

    // [1] Retry sends ThreadSetupRetry.
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('1'));
    steady.wait_for_request(|b| matches!(b, RequestBody::ThreadSetupRetry { .. }));
    wait_for_outcome(&mut driver, |o| {
        matches!(o, Outcome::Result(ResponseBody::ThreadSetupRetried))
    });

    // [2] Continue anyway sends ThreadSetupContinue.
    click_on(&mut driver, "[2] Continue anyway");
    steady.wait_for_request(|b| matches!(b, RequestBody::ThreadSetupContinue { .. }));
    wait_for_outcome(&mut driver, |o| {
        matches!(o, Outcome::Result(ResponseBody::ThreadSetupContinued))
    });

    // `setup_not_failed` is treated as already done (no error notice).
    fail_not_failed.store(true, std::sync::atomic::Ordering::SeqCst);
    driver.key(KeyCode::Char('1'));
    wait_for_outcome(&mut driver, |o| {
        matches!(
            o,
            Outcome::Error(RequestError {
                code: ErrorCode::SetupNotFailed,
                ..
            })
        )
    });
    assert_hides(&driver, "Setup is not failed");

    // [3] Open setup Terminal opens the last `setup` Tab (`term-setup-2`).
    driver.key(KeyCode::Char('3'));
    steady.wait_for_request(|b| {
        matches!(
            b,
            RequestBody::Subscribe {
                stream: Stream::Terminal { terminal_id, .. },
                ..
            } if terminal_id.as_str() == "term-setup-2"
        )
    });
}

#[test]
fn interrupted_turn_banner_continues_without_clobbering_draft() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, _log) = open_idle(
        &steady,
        json!({ "state": "interrupted" }),
        vec![
            user("m1", "Fix the build"),
            started(),
            set_turn("m1"),
            finished("f1", json!({ "type": "interrupted", "reason": "user" })),
        ],
    );

    type_text(&mut driver, "keep my draft");
    assert_shows(&driver, "Turn interrupted");
    assert_shows(&driver, "The last Turn was interrupted by you.");
    assert_shows(&driver, "[1] Continue");
    assert_app_snapshots!(driver, "banner_interrupted");

    // Clicking `[1] Continue` sends the continue message while keeping the composer Draft intact.
    click_on(&mut driver, "[1] Continue");
    steady.wait_for_request(|b| matches!(b, RequestBody::ThreadSend { .. }));
    assert!(asked(&steady).contains(&RequestBody::ThreadSend {
        thread_id: ThreadId::new(THREAD),
        text: "Continue where you left off.".to_owned(),
        follow_up: None,
        attachments: Vec::new(),
    }));
    assert_shows(&driver, "keep my draft");
}

#[test]
fn help_shows_active_question_and_approval_keys() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    let question = json!({
        "type": "question",
        "request_id": "req-help",
        "prompts": [{
            "id": "p1",
            "text": "Pick one?",
            "choices": [{ "id": "a", "label": "Alpha" }],
            "multi_select": false,
            "free_text": false,
            "required": false,
        }],
    });
    log.stream(&mut driver, [create("q1", question)]);

    driver.key(KeyCode::F(1));
    assert_shows(&driver, "question");
    assert_shows(&driver, "Select a choice");
    assert_shows(&driver, "Skip this optional question");
    driver.key(KeyCode::Esc);

    log.stream(
        &mut driver,
        [resolve_item(
            "q1",
            json!({ "type": "answered", "answers": [{ "prompt_id": "p1", "choices": ["a"] }] }),
        )],
    );
    let approval = json!({
        "type": "approval_request",
        "request_id": "apr-help",
        "tool_name": "Bash",
        "tool_kind": "command",
        "input": { "command": "cargo test" },
        "title": "Run tests",
        "can_always_allow": true,
    });
    log.stream(&mut driver, [create("a1", approval)]);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "approval");
    assert_shows(&driver, "Approve the open request");
    assert_shows(&driver, "Always allow the open request");
    assert_shows(&driver, "Deny the open request");
}

#[test]
fn usage_limit_without_reset_time_and_setup_failed_without_tab_handle_edge_cases() {
    // Usage limit with unknown reset time hides `Resume at reset` and treats `not_waiting_for_reset`
    // as already done.
    let steady = FakeSteady::new();
    steady.respond_with(|body, _| match body {
        RequestBody::ThreadResumeNow { .. } => Some(Outcome::Error(RequestError {
            code: ErrorCode::NotWaitingForReset,
            message: "Thread is not waiting for reset".to_owned(),
            details: None,
        })),
        _ => None,
    });
    let (mut driver, _log) = open_idle(
        &steady,
        json!({ "state": "waiting_for_reset" }),
        vec![
            user("m1", "Fix the build"),
            started(),
            set_turn("m1"),
            finished("f1", json!({ "type": "failed" })),
        ],
    );
    assert_shows(&driver, "reset time unknown");
    assert_shows(&driver, "[1] Resume now");
    assert_shows(&driver, "[2] Switch profile");
    assert_hides(&driver, "Resume at reset");

    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('1'));
    wait_for_outcome(&mut driver, |o| {
        matches!(
            o,
            Outcome::Error(RequestError {
                code: ErrorCode::NotWaitingForReset,
                ..
            })
        )
    });
    assert_hides(&driver, "Thread is not waiting for reset");

    // Setup failed without any setup Tab in layout informs the user cleanly.
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, _log) = open_idle(&steady, json!({ "state": "setup_failed" }), Vec::new());
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('3'));
    assert_shows(&driver, "No setup Terminal Tab is open for this Thread");
}

#[test]
fn normal_digit_clears_stale_text_and_blocks_undo_resurrection() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    let q = json!({
        "type": "question",
        "request_id": "req-stale",
        "prompts": [{
            "id": "p1",
            "text": "Pick one or type",
            "choices": [
                { "id": "a", "label": "Alpha" },
                { "id": "b", "label": "Beta" },
            ],
            "multi_select": false,
            "free_text": true,
            "required": true,
        }],
    });
    log.stream(&mut driver, [create("q1", q)]);

    // Type text, delete it via Vim `Esc dd`, select choice 1, then press `u` — deleted text must
    // NOT resurrect alongside the selected choice.
    type_text(&mut driver, "resurrected text");
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('d'));
    driver.key(KeyCode::Char('d'));
    driver.key(KeyCode::Char('1'));
    assert_shows(&driver, "● Alpha");
    driver.key(KeyCode::Char('u'));
    assert_hides(&driver, "resurrected text");

    // Typing fresh text, entering NORMAL, and selecting choice 2 clears the text so Enter sends
    // choice 2 instead of stale text.
    driver.key(KeyCode::Char('i'));
    type_text(&mut driver, "stale text");
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('2'));
    assert_shows(&driver, "● Beta");
    assert_hides(&driver, "stale text");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|b| matches!(b, RequestBody::QuestionAnswer { .. }));
    assert!(asked(&steady).contains(&RequestBody::QuestionAnswer {
        thread_id: ThreadId::new(THREAD),
        request_id: HarnessRequestId::new("req-stale"),
        answers: vec![PromptAnswer {
            prompt_id: PromptId::new("p1"),
            choices: vec![ChoiceId::new("b")],
            other: None,
        }],
    }));
}

#[test]
fn empty_and_choices_only_text_defaults_are_ignored_and_mutations_blocked() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    let q2 = json!({
        "type": "question",
        "request_id": "req-empty-default",
        "prompts": [
            {
                "id": "p1",
                "text": "Required text",
                "choices": [],
                "multi_select": false,
                "free_text": true,
                "required": true,
                "default": { "type": "text", "text": "\x1b[31m\x1b[0m" },
            },
            {
                "id": "p2",
                "text": "Choices only",
                "choices": [{ "id": "x", "label": "X" }],
                "multi_select": false,
                "free_text": false,
                "required": true,
                "default": { "type": "text", "text": "must not appear" },
            },
        ],
    });
    log.stream(
        &mut driver,
        [
            text("a1", "assistant_message", "See https://example.com/path"),
            create("q2", q2),
        ],
    );
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Type an answer before submitting");
    type_text(&mut driver, "real answer");
    driver.key(KeyCode::Enter);
    assert_hides(&driver, "must not appear");

    // Block C-j in INSERT, and C-j / S-Enter in NORMAL on choices-only prompt.
    driver.key(control('j'));
    driver.key(KeyCode::Esc);
    driver.key(control('j'));
    driver.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));

    // Quick Select paste (prefix f, then capital label) on choices-only prompt is refused.
    driver.key(control(' '));
    driver.key(KeyCode::Char('f'));
    driver.key(KeyCode::Char('A'));
    assert_shows(&driver, "This question only accepts the listed choices");
    assert_hides(&driver, "› https://example.com/path");

    driver.key(KeyCode::Char('1'));
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|b| {
        matches!(
            b,
            RequestBody::QuestionAnswer { request_id, .. } if request_id.as_str() == "req-empty-default"
        )
    });
}

#[test]
fn submitting_question_blocks_all_composer_edits_until_settled() {
    let steady = FakeSteady::new();
    // Withhold QuestionAnswered so the draft remains in `submitting: true`.
    steady.respond_with(|body, _| match body {
        RequestBody::ThreadSetDraft { .. } => Some(Outcome::Result(ResponseBody::ThreadDraftSet)),
        _ => None,
    });
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    let q = json!({
        "type": "question",
        "request_id": "req-inflight",
        "prompts": [{
            "id": "p1",
            "text": "Explain?",
            "choices": [],
            "multi_select": false,
            "free_text": true,
            "required": true,
        }],
    });
    log.stream(&mut driver, [create("q1", q)]);
    type_text(&mut driver, "keep me");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|b| matches!(b, RequestBody::QuestionAnswer { .. }));
    assert_shows(&driver, "Enter sending…");

    // None of C-u, C-w, C-j, C-d, paste, A-Enter, or NORMAL `x`/`dd`/`C-c` clear mutate composer.
    driver.key(control('u'));
    driver.key(control('w'));
    driver.key(control('j'));
    driver.key(control('d'));
    driver.paste("extra");
    driver.key(alt(KeyCode::Enter));
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('x'));
    driver.key(control('c'));
    assert_shows(&driver, "keep me");
    assert_hides(&driver, "extra");
    assert!(
        !asked(&steady)
            .iter()
            .any(|b| matches!(b, RequestBody::ThreadSend { .. })),
        "A-Enter must not steal text from a submitting question"
    );
}

#[test]
fn harness_list_retries_when_reopening_switch_profile_after_error() {
    let steady = FakeSteady::new();
    let fail_first = std::sync::atomic::AtomicBool::new(true);
    let harnesses = harnesses_fixture();
    steady.respond_with(move |body, _| match body {
        RequestBody::HarnessList => {
            if fail_first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                Some(Outcome::Error(RequestError {
                    code: ErrorCode::UnknownRequest,
                    message: "temporary failure".to_owned(),
                    details: None,
                }))
            } else {
                Some(Outcome::Result(ResponseBody::HarnessList {
                    harnesses: harnesses.clone(),
                }))
            }
        }
        _ => None,
    });
    let (mut driver, _log) = open_idle(
        &steady,
        json!({ "state": "waiting_for_reset" }),
        vec![
            user("m1", "Fix the build"),
            started(),
            set_turn("m1"),
            finished("f1", json!({ "type": "failed" })),
        ],
    );
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('2'));
    wait_for_outcome(
        &mut driver,
        |o| matches!(o, Outcome::Error(RequestError { message, .. }) if message == "temporary failure"),
    );
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('2'));
    wait_for_outcome(&mut driver, |o| {
        matches!(o, Outcome::Result(ResponseBody::HarnessList { .. }))
    });
    assert_shows(&driver, "Codex Work");
}

#[test]
fn a_left_moves_word_backward_without_prev_step_and_in_emacs_while_prefix_backspace_ignores_hidden_dock()
 {
    // 1. Without a question open, A-Left moves backward one word in the composer.
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, mut log) = open(&steady, json!({ "state": "idle" }));
    type_text(&mut driver, "hello world");
    driver.key(alt(KeyCode::Left));
    type_text(&mut driver, "big ");
    assert_shows(&driver, "hello big world");

    // 2. With a two-step question open, on step 0 A-Left still moves word-backward.
    let q = json!({
        "type": "question",
        "request_id": "req-nav",
        "prompts": [
            {
                "id": "p1",
                "header": "First",
                "text": "First prompt",
                "choices": [],
                "multi_select": false,
                "free_text": true,
                "required": true,
            },
            {
                "id": "p2",
                "header": "Second",
                "text": "Second prompt",
                "choices": [],
                "multi_select": false,
                "free_text": true,
                "required": true,
            },
        ],
    });
    log.stream(&mut driver, [create("q1", q)]);
    type_text(&mut driver, "foo bar");
    driver.key(alt(KeyCode::Left));
    type_text(&mut driver, "x ");
    assert_shows(&driver, "foo x bar");

    // Advance to step 1 (2 of 2).
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Second · 2 of 2");

    // While focused on Sidebar, prefix Backspace must NOT step back the hidden docked question,
    // while clicking `← back` on the visible dock focuses the composer and steps back.
    driver.key(KeyCode::Esc);
    driver.key(control('w'));
    driver.key(KeyCode::Char('w')); // Conversation
    driver.key(control('w'));
    driver.key(KeyCode::Char('w')); // Sidebar
    driver.key(control(' '));
    driver.key(KeyCode::Backspace);
    assert_shows(&driver, "Second · 2 of 2");
    click_on(&mut driver, "← back");
    assert_shows(&driver, "First · 1 of 2");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Second · 2 of 2");

    // In Emacs preset on step 1, A-Left still moves word-backward in the composer; C-z Backspace
    // steps back to 1 of 2.
    driver.save_config("keys.preset = 'emacs'");
    type_text(&mut driver, "alpha beta");
    driver.key(alt(KeyCode::Left));
    type_text(&mut driver, "mid ");
    assert_shows(&driver, "alpha mid beta");
    assert_shows(&driver, "Second · 2 of 2");
    driver.key(control('z'));
    driver.key(KeyCode::Backspace);
    assert_shows(&driver, "First · 1 of 2");
}

#[test]
fn multiselect_digit_to_text_works_after_untoggling_all_choices() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    let q = json!({
        "type": "question",
        "request_id": "req-untoggle",
        "prompts": [{
            "id": "p1",
            "text": "Pick or type retries",
            "choices": [
                { "id": "c1", "label": "One" },
                { "id": "c2", "label": "Two" },
            ],
            "multi_select": true,
            "free_text": true,
            "required": true,
        }],
    });
    log.stream(&mut driver, [create("q1", q)]);

    // Toggle 1 ON, then toggle 1 OFF (selected is empty again), then type "2 retries".
    driver.key(KeyCode::Char('1'));
    assert_shows(&driver, "☑ One");
    driver.key(KeyCode::Char('1'));
    assert_shows(&driver, "☐ One");
    type_text(&mut driver, "2 retries");
    assert_shows(&driver, "2 retries");
    assert_shows(&driver, "☐ Two");

    driver.key(KeyCode::Enter);
    steady.wait_for_request(|b| matches!(b, RequestBody::QuestionAnswer { .. }));
    assert!(asked(&steady).contains(&RequestBody::QuestionAnswer {
        thread_id: ThreadId::new(THREAD),
        request_id: HarnessRequestId::new("req-untoggle"),
        answers: vec![PromptAnswer {
            prompt_id: PromptId::new("p1"),
            choices: Vec::new(),
            other: Some("2 retries".to_owned()),
        }],
    }));
}

#[test]
fn offscreen_cursor_on_newer_approval_falls_back_to_oldest_open_approval() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let spacer: String = (1..=35)
        .map(|i| format!("filler line {i}"))
        .collect::<Vec<_>>()
        .join("  \n");
    let a1 = json!({
        "type": "approval_request",
        "request_id": "apr-old",
        "tool_name": "Bash",
        "tool_kind": "command",
        "input": { "command": "echo oldest" },
        "title": "Oldest approval",
        "can_always_allow": false,
    });
    let a2 = json!({
        "type": "approval_request",
        "request_id": "apr-new",
        "tool_name": "Bash",
        "tool_kind": "command",
        "input": { "command": "echo newest" },
        "title": "Newest approval",
        "can_always_allow": false,
    });
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    log.stream(
        &mut driver,
        [
            create("a1", a1),
            text("mid", "assistant_message", &spacer),
            create("a2", a2),
        ],
    );

    // Focus Conversation, explicitly place cursor on a2, then PageUp so a2 scrolls off-screen
    // while a1 becomes visible and the visible cursor lands on `mid` (non-approval).
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('k'));
    driver.key(KeyCode::Char('j'));
    assert_shows(&driver, "echo newest");
    driver.key(KeyCode::PageUp);
    assert_shows(&driver, "echo oldest");
    assert_hides(&driver, "echo newest");

    // Pressing `y` must approve `apr-old` (oldest), NOT the off-screen `apr-new`.
    driver.key(KeyCode::Char('y'));
    steady.wait_for_request(|b| matches!(b, RequestBody::ApprovalAnswer { .. }));
    assert!(asked(&steady).contains(&RequestBody::ApprovalAnswer {
        thread_id: ThreadId::new(THREAD),
        request_id: HarnessRequestId::new("apr-old"),
        option_id: ApprovalOptionId::new("allow"),
        message: None,
    }));
}

#[test]
fn unsanitized_choice_id_fallback_is_cleaned_in_dock_and_card() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    let q = json!({
        "type": "question",
        "request_id": "req-sanitize-id",
        "prompts": [{
            "id": "p1",
            "text": "Choose",
            "choices": [{
                "id": "\x1b[31mraw\nid\x1b[0m",
                "label": "\x1b[32m   \x1b[0m",
            }],
            "multi_select": false,
            "free_text": false,
            "required": true,
        }],
    });
    log.stream(&mut driver, [create("q1", q)]);
    assert_hides(&driver, "\x1b[");
    assert_shows(&driver, "1 ○ raw id");
    assert_shows(&driver, "○ raw id");
}

#[test]
fn settled_request_survives_switching_threads_before_log_reloads() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let other_thread = "01KCRT00000000000000000002";
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    steady.upsert_index_record(
        "thread",
        other_thread,
        json!({
            "cwd": CWD,
            "title": "Other thread",
            "profile": "claude",
            "harness": "claude",
            "state": "idle",
            "project_id": "stead",
            "updated_at": "2026-12-24T10:00:00.000Z",
        }),
    );
    steady.append_thread_log(&ThreadId::new(other_thread), []);
    driver.wait_for(is_index_change);

    let q = json!({
        "type": "question",
        "request_id": "req-settled",
        "prompts": [{
            "id": "p1",
            "header": "Once",
            "text": "Answer once?",
            "choices": [{ "id": "yes", "label": "Yes" }],
            "multi_select": false,
            "free_text": false,
            "required": true,
        }],
    });
    log.stream(&mut driver, [create("q1", q)]);
    driver.key(KeyCode::Char('1'));
    driver.key(KeyCode::Enter);
    wait_for_outcome(&mut driver, |o| {
        matches!(o, Outcome::Result(ResponseBody::QuestionAnswered))
    });
    assert_hides(&driver, "── Question · Once");

    // Switch to the other Thread and right back BEFORE Patch::Resolve ever arrives.
    driver.key(alt(KeyCode::Char('J')));
    driver.wait_for(is_snapshot);
    driver.key(alt(KeyCode::Char('K')));
    driver.wait_for(is_snapshot);

    // The unresolved snapshot must NOT re-dock the already-settled question.
    assert_hides(&driver, "── Question · Once");
}

#[test]
fn non_live_or_rewound_approval_cards_do_not_show_or_accept_approval_actions() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, mut log) = open(&steady, json!({ "state": "idle" }));
    let mut migrated = create(
        "a-mig",
        json!({
            "type": "approval_request",
            "request_id": "apr-mig",
            "tool_name": "Bash",
            "tool_kind": "command",
            "input": { "command": "echo migrated" },
            "title": "Migrated",
            "can_always_allow": true,
        }),
    );
    migrated["item"]["origin"] = json!("migrated");
    let rewound = create(
        "a-rw",
        json!({
            "type": "approval_request",
            "request_id": "apr-rw",
            "tool_name": "Bash",
            "tool_kind": "command",
            "input": { "command": "echo rewound" },
            "title": "Rewound",
            "can_always_allow": true,
        }),
    );
    log.stream(
        &mut driver,
        [
            migrated,
            rewound,
            patch(
                "a-rw",
                json!({ "type": "mark_rewound", "rewind_id": "rw1" }),
            ),
        ],
    );

    assert_shows(&driver, "echo migrated");
    assert_hides(&driver, "y Approve");
    assert_hides(&driver, "n Deny");

    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('y'));
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('y'));
    assert!(
        !asked(&steady)
            .iter()
            .any(|b| matches!(b, RequestBody::ApprovalAnswer { .. })),
        "non-live/rewound approvals must not be answered"
    );
}

#[test]
fn emacs_help_and_remapped_keys_follow_live_keymap_without_hijacking_copy_item() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, mut log) = open_idle(
        &steady,
        json!({ "state": "setup_failed" }),
        vec![user("m1", "Fix the build")],
    );

    // 1. In Emacs preset, F1 help for banner and approval says `(conversation)`, never `NORMAL`.
    driver.save_config("keys.preset = 'emacs'");
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "banner (conversation)");
    assert_hides(&driver, "NORMAL");
    driver.key(KeyCode::Esc);

    let approval = json!({
        "type": "approval_request",
        "request_id": "apr-remap",
        "tool_name": "Bash",
        "tool_kind": "command",
        "input": { "command": "cargo test" },
        "title": "Run tests",
        "can_always_allow": true,
    });
    put_thread(&steady, json!({ "state": "waiting_on_user" }));
    driver.wait_for(is_index_change);
    log.stream(&mut driver, [create("a1", approval)]);
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "approval (conversation)");
    assert_hides(&driver, "NORMAL");
    driver.key(KeyCode::Esc);

    // 2. Remapping `copy_item` to `c` in Conversation and `approve` to `a` in composer.normal:
    //    pressing `c` in Conversation copies instead of approving, and card footer + help show `a`.
    driver.save_config(
        "[keys]\npreset = 'vim'\n\
         [keys.conversation]\n'c' = 'copy_item'\n\
         [keys.composer.normal]\n'a' = 'approve'\n'y' = 'none'\n",
    );
    driver.key(KeyCode::Esc); // NORMAL
    assert_shows(&driver, "a Approve");
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "a");
    assert_shows(&driver, "Approve the open request");
    driver.key(KeyCode::Esc);

    driver.key(KeyCode::Esc); // Conversation
    driver.key(KeyCode::Char('c'));
    assert!(
        !driver.app().copied.borrow().is_empty(),
        "remapped copy_item must copy instead of approving"
    );
    assert!(
        !asked(&steady)
            .iter()
            .any(|b| matches!(b, RequestBody::ApprovalAnswer { .. })),
        "remapped copy_item must not trigger ApprovalAnswer"
    );
}

#[test]
fn conversation_shift_y_enhanced_key_triggers_always_allow() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    let approval = json!({
        "type": "approval_request",
        "request_id": "apr-kitty-shift-y",
        "tool_name": "Bash",
        "tool_kind": "command",
        "input": { "command": "cargo test" },
        "title": "Run tests",
        "can_always_allow": true,
    });
    log.stream(&mut driver, [create("a1", approval)]);

    // Move focus to Conversation, then send Kitty/enhanced Shift+Y (`'y'` with SHIFT).
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    driver.key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::SHIFT));
    steady.wait_for_request(|b| matches!(b, RequestBody::ApprovalAnswer { .. }));
    assert!(asked(&steady).contains(&RequestBody::ApprovalAnswer {
        thread_id: ThreadId::new(THREAD),
        request_id: HarnessRequestId::new("apr-kitty-shift-y"),
        option_id: ApprovalOptionId::new("allow_always"),
        message: None,
    }));
    assert!(
        driver.app().copied.borrow().is_empty(),
        "Shift+Y on open approval must not fall through to CopyThreadId"
    );
}

#[test]
fn help_respects_focus_overlays_pending_edit_and_visible_approval_cursor() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    put_queue(&steady, &[("q-msg-1", "follow up")]);

    let mut open_items = OpenItemsRecord::empty(ProjectId::new("stead"));
    let layout: ThreadLayout = serde_json::from_value(json!({
        "version": 1,
        "revision": 1,
        "conversation_pane": { "terminal": "term-pane", "visible": true },
        "tabs": [{
            "id": "t-term",
            "kind": "terminal",
            "name": "shell",
            "root": {
                "split": "beside",
                "children": [
                    { "weight": 1.0, "node": { "pane": "term-1" } },
                    { "weight": 1.0, "node": { "pane": "term-2" } },
                ],
            },
        }],
    }))
    .unwrap();
    open_items.layouts.insert(ThreadId::new(THREAD), layout);
    steady.upsert_index_record(
        "open_items",
        "stead",
        serde_json::to_value(open_items).unwrap(),
    );

    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    let question = json!({
        "type": "question",
        "request_id": "req-help-ctx",
        "prompts": [
            {
                "id": "p1",
                "text": "First",
                "choices": [
                    { "id": "a", "label": "Alpha" },
                    { "id": "b", "label": "Beta" },
                ],
                "multi_select": false,
                "free_text": true,
                "required": true,
            },
            {
                "id": "p2",
                "text": "Second",
                "choices": [{ "id": "c", "label": "Gamma" }],
                "multi_select": false,
                "free_text": true,
                "required": true,
            },
        ],
    });
    log.stream(&mut driver, [create("q1", question)]);

    // 1. Composer shows `Browse choices and previews`; Conversation omits it.
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "question");
    assert_shows(&driver, "Browse choices and previews");
    driver.key(KeyCode::Esc);

    driver.key(KeyCode::Esc); // NORMAL
    driver.key(KeyCode::Esc); // Conversation
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "question");
    assert_shows(&driver, "Select a choice");
    assert_hides(&driver, "Browse choices and previews");
    driver.key(KeyCode::Esc);

    // 2. While editing a Pending message (A-Up), F1 hides the inactive `question` group.
    driver.key(KeyCode::Char('i'));
    driver.key(alt(KeyCode::Up));
    assert_shows(&driver, "editing · Enter saves");
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "composer.insert");
    assert_hides(&driver, "Browse choices and previews");
    assert_hides(&driver, "Confirm and next question");
    assert_hides(&driver, "Select a choice");
    driver.key(KeyCode::Esc); // close help
    driver.key(alt(KeyCode::Down)); // back to Draft/question

    // 3. Pending, Sidebar, Resize mode, Terminal Tab, Terminal Popup, and Full-screen Terminal
    //    do not advertise inactive question/banner/approval groups.
    driver.key(KeyCode::Esc); // NORMAL
    driver.key(KeyCode::Char('Q')); // Focus::Pending
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "pending");
    assert_hides(&driver, "Select a choice");
    assert_hides(&driver, "Confirm and next question");
    driver.key(KeyCode::Esc);

    driver.key(control('w'));
    driver.key(KeyCode::Char('w')); // Conversation
    driver.key(control('w'));
    driver.key(KeyCode::Char('w')); // Sidebar
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "sidebar");
    assert_hides(&driver, "Select a choice");
    assert_hides(&driver, "Confirm and next question");
    driver.key(KeyCode::Esc);

    // Conversation terminal Pane hides dock help.
    driver.key(control('w'));
    driver.key(KeyCode::Char('w')); // Terminal Pane
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "terminal");
    assert_hides(&driver, "Select a choice");
    assert_hides(&driver, "Confirm and next question");
    driver.key(KeyCode::Esc);

    // Terminal Tab and Resize mode on that Tab hide dock help.
    driver.key(control(' '));
    driver.key(KeyCode::Char('n')); // NextTab -> t-term
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "terminal");
    assert_hides(&driver, "Select a choice");
    assert_hides(&driver, "Confirm and next question");
    driver.key(KeyCode::Esc);

    driver.key(control(' '));
    driver.key(KeyCode::Char('r')); // Resize mode on split terminal Tab
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "resize");
    assert_hides(&driver, "Select a choice");
    assert_hides(&driver, "Confirm and next question");
    driver.key(KeyCode::Esc); // close help
    driver.key(KeyCode::Esc); // leave resize mode

    driver.key(control(' '));
    driver.key(KeyCode::Char('p')); // back to conversation Tab
    driver.key(control('\\'));
    driver.key(control('n')); // leave terminal pane back to Composer

    // Terminal Popup (while underlying focus is still Composer) hides dock help.
    driver.open_terminal_popup(Launch::command("shell"), PopupPlace::Here);
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "terminal");
    assert_hides(&driver, "Select a choice");
    assert_hides(&driver, "Browse choices and previews");
    driver.key(KeyCode::Esc); // close help
    driver.key(control(' '));
    driver.key(KeyCode::Char('x')); // close terminal popup

    // Full-screen Terminal hides dock help.
    driver.open_full_screen_terminal(&TerminalId::new("term-full"), "Shell");
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "terminal");
    assert_hides(&driver, "Select a choice");
    assert_hides(&driver, "Browse choices and previews");
    driver.key(KeyCode::Esc);
    driver.key(control(' '));
    driver.key(KeyCode::Char('x')); // close full-screen terminal

    // 4. Resolve question and stream two approvals with different `can_always_allow`:
    //    `a1` (oldest, false) and `a2` (newest, true) separated by filler lines.
    let spacer: String = (1..=35)
        .map(|i| format!("spacer line {i}"))
        .collect::<Vec<_>>()
        .join("  \n");
    log.stream(
        &mut driver,
        [
            resolve_item(
                "q1",
                json!({ "type": "answered", "answers": [
                    { "prompt_id": "p1", "choices": ["a"] },
                    { "prompt_id": "p2", "choices": ["c"] },
                ] }),
            ),
            create(
                "a1",
                json!({
                    "type": "approval_request",
                    "request_id": "apr-old-no-always",
                    "tool_name": "Bash",
                    "tool_kind": "command",
                    "input": { "command": "echo old" },
                    "title": "Old",
                    "can_always_allow": false,
                }),
            ),
            text("mid", "assistant_message", &spacer),
            create(
                "a2",
                json!({
                    "type": "approval_request",
                    "request_id": "apr-new-always",
                    "tool_name": "Bash",
                    "tool_kind": "command",
                    "input": { "command": "echo new" },
                    "title": "New",
                    "can_always_allow": true,
                }),
            ),
        ],
    );

    // Focus Conversation on visible `a2` -> F1 includes Always allow.
    driver.key(KeyCode::Esc); // NORMAL
    driver.key(KeyCode::Esc); // Conversation
    driver.key(KeyCode::Char('k'));
    driver.key(KeyCode::Char('j'));
    assert_shows(&driver, "echo new");
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "Always allow the open request");
    driver.key(KeyCode::Esc);

    // Scroll `a2` off-screen so `answer_approval` targets `a1` (`can_always_allow: false`):
    // F1 must also omit Always allow rather than reading raw off-screen `folds.cursor`.
    driver.key(KeyCode::PageUp);
    driver.key(KeyCode::PageUp);
    assert_shows(&driver, "echo old");
    assert_hides(&driver, "echo new");
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "Approve the open request");
    assert_shows(&driver, "Deny the open request");
    assert_hides(&driver, "Always allow the open request");
    driver.key(KeyCode::Esc);

    // Active Find in Conversation with cursor off an approval card takes `n` for FindNext,
    // so F1 omits `Deny` while keeping `Approve`.
    driver.key(KeyCode::Char('/'));
    type_text(&mut driver, "spacer line 1");
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "Approve the open request");
    assert_hides(&driver, "Deny the open request");
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc); // clear find

    // 5. Banner (`setup_failed`) does not show in Sidebar or Pending F1 help, or while editing a
    //    Pending message, and shows `banner (NORMAL or conversation)` in Vim Composer(Insert).
    log.stream(
        &mut driver,
        [
            resolve_item(
                "a1",
                json!({ "type": "answered", "decision": "allow_once" }),
            ),
            resolve_item(
                "a2",
                json!({ "type": "answered", "decision": "allow_once" }),
            ),
        ],
    );
    put_thread(&steady, json!({ "state": "setup_failed" }));
    driver.wait_for(is_index_change);
    driver.key(KeyCode::Char('i')); // Composer(Insert)
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "banner (NORMAL or conversation)");
    driver.key(KeyCode::Esc);

    driver.key(alt(KeyCode::Up)); // editing Pending message
    assert_shows(&driver, "editing · Enter saves");
    driver.key(KeyCode::F(1));
    assert_hides(&driver, "banner");
    assert_hides(&driver, "Continue anyway");
    driver.key(KeyCode::Esc);
    driver.key(alt(KeyCode::Down)); // back to Draft

    driver.key(KeyCode::Esc); // NORMAL
    driver.key(KeyCode::Char('Q')); // Focus::Pending
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "pending");
    assert_hides(&driver, "banner");
    assert_hides(&driver, "Continue anyway");
    driver.key(KeyCode::Esc);

    driver.key(control('w'));
    driver.key(KeyCode::Char('w')); // Conversation
    driver.key(control('w'));
    driver.key(KeyCode::Char('w')); // Sidebar
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "sidebar");
    assert_hides(&driver, "banner");
    assert_hides(&driver, "Continue anyway");
    driver.key(KeyCode::Esc);
}

#[test]
fn approval_keys_and_help_respect_insert_emacs_global_and_conversation_remaps() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    let approval = json!({
        "type": "approval_request",
        "request_id": "apr-key-matrix",
        "tool_name": "Bash",
        "tool_kind": "command",
        "input": { "command": "cargo check" },
        "title": "Check build",
        "can_always_allow": false,
    });
    log.stream(&mut driver, [create("a1", approval)]);

    // 1. Direct bindings in `[keys.composer.insert]` show in card footers and F1 without fallback
    //    hint.
    driver.save_config(
        "[keys]\npreset = 'vim'\n\
         [keys.composer.insert]\n'A-y' = 'approve'\n'A-d' = 'deny'\n",
    );
    assert_shows(&driver, "A-y Approve");
    assert_shows(&driver, "A-d Deny");
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "A-y");
    assert_shows(&driver, "A-d");
    assert_hides(&driver, "approval (NORMAL or conversation)");
    assert_hides(&driver, "(NORMAL or conversation)");
    driver.key(KeyCode::Esc);

    // 2. Partial direct binding in `[keys.composer.emacs]` shows `A-y Approve` on card footer,
    //    omits `(conversation)` from the group header and `Approve`, and keeps it on `Deny`.
    driver.save_config(
        "[keys]\npreset = 'emacs'\n\
         [keys.composer.emacs]\n'A-y' = 'approve'\n",
    );
    assert_shows(&driver, "A-y Approve");
    assert_shows(&driver, "n Deny");
    driver.key(KeyCode::F(1));
    assert_hides(&driver, "approval (conversation)");
    assert_shows(&driver, "A-y");
    assert_shows(&driver, "Deny the open request (conversation)");
    driver.key(KeyCode::Esc);

    // 3. Unbinding `y` in `[keys.composer.normal]` while keeping Conversation's default keeps
    //    `y Approve` in Composer(Insert) by falling back to Conversation.
    driver.save_config(
        "[keys]\npreset = 'vim'\n\
         [keys.composer.normal]\n'y' = 'none'\n",
    );
    assert_shows(&driver, "y Approve");
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "Approve the open request (conversation)");
    assert_shows(&driver, "Deny the open request (NORMAL or conversation)");
    driver.key(KeyCode::Esc);

    // 4. Remapping `[keys.conversation] 'a' = 'approve'` updates visible approval cards even when
    //    focus is in Sidebar, while Sidebar F1 hides `approval` unless bound there.
    driver.save_config(
        "[keys]\npreset = 'vim'\n\
         [keys.conversation]\n'a' = 'approve'\n",
    );
    driver.key(KeyCode::Esc); // NORMAL
    driver.key(control('w'));
    driver.key(KeyCode::Char('w')); // Conversation
    driver.key(control('w'));
    driver.key(KeyCode::Char('w')); // Sidebar
    assert_shows(&driver, "a Approve");
    assert_hides(&driver, "y Approve");
    driver.key(KeyCode::F(1));
    assert_hides(&driver, "Approve the open request");
    driver.key(KeyCode::Esc);

    // 5. Explicitly binding `[keys.sidebar] 'a' = 'approve'` shows only `Approve` in Sidebar F1.
    driver.save_config(
        "[keys]\npreset = 'vim'\n\
         [keys.sidebar]\n'a' = 'approve'\n",
    );
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "Approve the open request");
    assert_hides(&driver, "Deny the open request");
    driver.key(KeyCode::Esc);

    // 6. Global bindings in `[keys.global]` apply directly in Sidebar and Composer(Insert)
    //    without fallback hints.
    driver.save_config(
        "[keys]\npreset = 'vim'\n\
         [keys.global]\n'A-y' = 'approve'\n'A-d' = 'deny'\n",
    );
    assert_shows(&driver, "A-y Approve");
    assert_shows(&driver, "A-d Deny");
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "Approve the open request");
    assert_shows(&driver, "Deny the open request");
    assert_hides(&driver, "(conversation)");
    driver.key(KeyCode::Esc);
    driver.key(control('w'));
    driver.key(KeyCode::Char('w')); // Composer(Insert)
    driver.key(KeyCode::F(1));
    assert_shows(&driver, "Approve the open request");
    assert_shows(&driver, "Deny the open request");
    assert_hides(&driver, "(NORMAL or conversation)");
    driver.key(KeyCode::Esc);
}

#[test]
fn newline_clears_single_select_pending_edit_blocks_choice_click_and_alt_left_respects_keymap() {
    let steady = FakeSteady::new();
    accept_dock_requests(&steady);
    put_queue(&steady, &[("q-msg-1", "queued note")]);
    let (mut driver, mut log) = open(&steady, json!({ "state": "waiting_on_user" }));
    let question = json!({
        "type": "question",
        "request_id": "req-r2-advisories",
        "prompts": [
            {
                "id": "p1",
                "header": "Step1",
                "text": "Pick or write",
                "choices": [
                    { "id": "a", "label": "Alpha" },
                    { "id": "b", "label": "Beta" },
                ],
                "multi_select": false,
                "free_text": true,
                "required": true,
            },
            {
                "id": "p2",
                "header": "Step2",
                "text": "Second step",
                "choices": [{ "id": "c", "label": "Gamma" }],
                "multi_select": false,
                "free_text": true,
                "required": true,
            },
        ],
    });
    log.stream(&mut driver, [create("q1", question)]);

    // 1. Selecting choice 1 then pressing C-j (Action::Newline) clears the single-select choice.
    driver.key(KeyCode::Char('1'));
    assert_shows(&driver, "● Alpha");
    driver.key(control('j'));
    assert_shows(&driver, "○ Alpha");
    assert_hides(&driver, "● Alpha");

    // 2. While editing a Pending message (A-Up), clicking a docked choice does not mutate it.
    driver.key(alt(KeyCode::Up));
    click_on(&mut driver, "1 ○ Alpha");
    assert_hides(&driver, "● Alpha");
    driver.key(KeyCode::Esc);
    driver.key(alt(KeyCode::Down)); // back to question composer

    // Clear newline, pick choice 1, advance to step 2.
    driver.key(KeyCode::Backspace);
    driver.key(KeyCode::Char('1'));
    assert_shows(&driver, "● Alpha");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Step2 · 2 of 2");

    // 3. Explicit `[keys.global] 'A-Left' = 'toggle_sidebar'` is not shadowed by docked question
    //    step-back and is omitted from F1 `Back to the previous question`.
    driver.save_config("[keys.global]\n'A-Left' = 'toggle_sidebar'\n");
    driver.key(KeyCode::F(1));
    assert_shows(
        &driver,
        "Left, C-Space Backspace   Back to the previous question",
    );
    assert_hides(&driver, "Left, A-Left");
    driver.key(KeyCode::Esc);

    driver.key(alt(KeyCode::Left));
    assert_shows(&driver, "Step2 · 2 of 2");

    // 4. While typing a Find query in Conversation, `A-Left` does not step back the docked
    //    question even under the default keymap.
    driver.save_config("[keys]\npreset = 'vim'\n");
    driver.key(KeyCode::Esc); // NORMAL
    driver.key(KeyCode::Esc); // Conversation
    driver.key(KeyCode::Char('/'));
    driver.key(alt(KeyCode::Left));
    assert_shows(&driver, "Step2 · 2 of 2");
}
