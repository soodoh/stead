//! Seam 1 tests for M2 approvals and questions (stable request ids across restart, validation,
//! first-answer-wins, holder-loss cancellation), nested Subagents and controls, Background work,
//! Harness-started Turn causes and owner activity, and Thread Environment index records.

mod common;

use std::fs;
use std::process::Command as ProcessCommand;
use std::sync::Arc;
use std::time::Duration;

use common::claude::{FakeClaude, Follower, outcomes, shape};
use common::{Home, outcome, wait_for, write_script};
use rusqlite::Connection;
use serde_json::{Value, json};
use stead_client::Client;
use stead_daemon::database::{Database, MIGRATIONS, WriteTx};
use stead_daemon::profile::Profiles;
use stead_daemon::serve::Options;
use stead_daemon::session::{Requests, SteadyRequests};
use stead_daemon::threads;
use stead_fake_harness::{Action, ApprovalSpec, Scenario, SubagentSpec, TurnSpec};
use stead_protocol::request::{ErrorCode, MAX_MESSAGE_LEN, Outcome, RequestBody, ResponseBody};
use stead_protocol::server::Principal;
use stead_protocol::thread::{
    BackgroundWorkId, BackgroundWorkKind, BackgroundWorkReport, THREAD_RECORD_KIND, ThreadState,
};
use stead_protocol::thread_log::{
    ApprovalAnswer, ApprovalDecision, ApprovalOptionId, ChoiceId, HarnessRequestId,
    InterruptReason, Item, ItemKind, ItemStatus, PromptAnswer, PromptId, QuestionAnswer,
    SubagentId, ThreadId, TurnCause, TurnOutcome,
};
use stead_protocol::{Timestamp, Ulid};

fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

fn result(client: &Client, body: RequestBody) -> ResponseBody {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Result(result) => result,
        Outcome::Error(error) => panic!("the request failed: {error:?}"),
    }
}

fn refusal(client: &Client, body: RequestBody) -> (ErrorCode, String) {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Error(error) => (error.code, error.message),
        Outcome::Result(result) => panic!("the request succeeded: {result:?}"),
    }
}

/// Subscribes to the Environment index on a fresh connection and waits until `ready` returns
/// `Some` for `thread_id`'s `thread` record.
fn wait_for_thread_index<T>(
    home: &Home,
    thread_id: &ThreadId,
    what: &str,
    ready: impl Fn(&Value) -> Option<T>,
) -> T {
    let (client, _) = home.connect();
    let sub = client.subscribe_environment_index();
    wait_for(what, || {
        while client.events().try_recv().is_ok() {}
        let (_, records) = client.environment_index(sub)?;
        records
            .get(THREAD_RECORD_KIND, thread_id.as_str())
            .and_then(&ready)
    })
}

/// Reads `thread_id`'s current `thread` record from the Environment index snapshot.
fn thread_index_record(home: &Home, thread_id: &ThreadId) -> Value {
    wait_for_thread_index(home, thread_id, "thread index record", |v| Some(v.clone()))
}

/// Requests wrapper that attributes every mutating request to a paired Device principal.
struct AsDevice(Ulid);

impl Requests for AsDevice {
    fn check(
        &self,
        body: &RequestBody,
        profiles: &Profiles,
        project_path: Option<&str>,
    ) -> Option<stead_protocol::request::RequestError> {
        SteadyRequests.check(body, profiles, project_path)
    }

    fn apply(
        &self,
        tx: &mut WriteTx<'_>,
        _: Principal,
        body: RequestBody,
        profiles: &Profiles,
        repo: Option<&str>,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        SteadyRequests.apply(tx, Principal::Device(self.0), body, profiles, repo, now)
    }

    fn answer(
        &self,
        connection: &Connection,
        principal: Principal,
        body: RequestBody,
    ) -> rusqlite::Result<Outcome> {
        SteadyRequests.answer(connection, principal, body)
    }
}

fn approval_action(request_id: &str) -> Action {
    Action::Approval(ApprovalSpec {
        request_id: Some(request_id.to_owned()),
        tool_use_id: "toolu_bash_1".to_owned(),
        tool_name: "Bash".to_owned(),
        title: Some("Run ls".to_owned()),
        decision_reason: Some("Runs a shell command".to_owned()),
        input: json!({ "command": "ls -la" }),
        permission_suggestions: vec![json!({
            "type": "addRules",
            "behavior": "allow",
            "destination": "session",
            "rules": [{ "toolName": "Bash", "ruleContent": "ls:*" }]
        })],
        suppress_always_allow_rule: false,
        auto_mode_unchecked: false,
        options: Vec::new(),
        timeout_ms: Some(15_000),
    })
}

fn question_action(request_id: &str) -> Action {
    Action::Question {
        request_id: Some(request_id.to_owned()),
        tool_use_id: "toolu_ask_1".to_owned(),
        questions: vec![
            json!({
                "header": "Target",
                "question": "Which environment?",
                "multiSelect": false,
                "options": [
                    { "label": "Dev", "description": "Local dev", "preview": "```sh\ndev\n```" },
                    { "label": "Prod", "description": "Production" }
                ]
            }),
            json!({
                "header": "Flags",
                "question": "Extra flags?",
                "multiSelect": true,
                "options": [
                    { "label": "Fast" },
                    { "label": "Verbose" }
                ]
            }),
        ],
        timeout_ms: Some(15_000),
    }
}

#[test]
fn approval_request_resolves_with_stable_id_and_first_answer_wins() {
    let home = Home::new();
    let turn = TurnSpec::new()
        .with_action(Action::tool_use(
            "toolu_bash_1",
            "Bash",
            json!({ "command": "ls -la" }),
        ))
        .with_action(approval_action("req-bash-1"))
        .with_action(Action::tool_result("toolu_bash_1", json!("ok"), false))
        .with_action(Action::text(["All done."]));
    FakeClaude::install(&home, &Scenario::claude().with_turn(turn));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("List files");

    let items = thread.wait_until("approval item", |items| {
        items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::ApprovalRequest { .. }))
    });
    let approval = items
        .iter()
        .find(|item| matches!(item.kind, ItemKind::ApprovalRequest { .. }))
        .unwrap();
    let ItemKind::ApprovalRequest {
        request_id,
        tool_name,
        can_always_allow,
        reason,
        options: opts,
        ..
    } = &approval.kind
    else {
        unreachable!();
    };
    assert_eq!(request_id.as_str(), "req-bash-1");
    assert_eq!(tool_name, "Bash");
    assert!(*can_always_allow);
    assert_eq!(reason.as_deref(), Some("Runs a shell command"));
    assert_eq!(
        opts.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
        ["allow", "allow_always", "deny"]
    );
    assert!(approval.resolution.is_none());

    // Thread state and Environment index record both report `waiting_on_user`.
    assert_eq!(thread.state(), ThreadState::WaitingOnUser);
    wait_for_thread_index(&home, &thread.thread_id, "waiting_on_user index", |rec| {
        (rec["state"] == "waiting_on_user").then_some(())
    });

    // Fresh session is refused while an approval is open.
    assert_eq!(
        refusal(
            &thread.client,
            RequestBody::ThreadFreshSession {
                thread_id: thread.thread_id.clone(),
            },
        )
        .0,
        ErrorCode::ThreadWorking
    );

    // Invalid option id is refused and leaves the approval open and unresolved.
    let (code, _) = refusal(
        &thread.client,
        RequestBody::ApprovalAnswer {
            thread_id: thread.thread_id.clone(),
            request_id: HarnessRequestId::new("req-bash-1"),
            option_id: ApprovalOptionId::new("nonexistent"),
            message: None,
        },
    );
    assert_eq!(code, ErrorCode::InvalidAnswer);
    assert_eq!(thread.state(), ThreadState::WaitingOnUser);

    // Valid answer resolves it via Patch::Resolve and unblocks the Turn.
    assert_eq!(
        result(
            &thread.client,
            RequestBody::ApprovalAnswer {
                thread_id: thread.thread_id.clone(),
                request_id: HarnessRequestId::new("req-bash-1"),
                option_id: ApprovalOptionId::new("allow"),
                message: None,
            },
        ),
        ResponseBody::ApprovalAnswered
    );

    // Second answer (new request id) gets AlreadyAnswered naming who answered.
    let (code, message) = refusal(
        &thread.client,
        RequestBody::ApprovalAnswer {
            thread_id: thread.thread_id.clone(),
            request_id: HarnessRequestId::new("req-bash-1"),
            option_id: ApprovalOptionId::new("deny"),
            message: None,
        },
    );
    assert_eq!(code, ErrorCode::AlreadyAnswered);
    assert!(
        message.contains("local client"),
        "expected who answered in error message: {message}"
    );

    let items = thread.wait_for_turns(1);
    assert_eq!(outcomes(&items), [TurnOutcome::Completed]);
    let resolved = items
        .iter()
        .find(|item| matches!(item.kind, ItemKind::ApprovalRequest { .. }))
        .unwrap();
    let resolution = resolved.resolution.as_ref().expect("resolved");
    assert_eq!(resolution.device_id, None);
    assert_eq!(resolution.thread_id, None);
    let parsed: ApprovalAnswer = serde_json::from_value(resolution.answer.clone()).unwrap();
    assert_eq!(
        parsed,
        ApprovalAnswer {
            decision: ApprovalDecision::AllowOnce,
            option_id: Some(ApprovalOptionId::new("allow")),
            message: None,
        }
    );
    wait_for_thread_index(&home, &thread.thread_id, "idle index", |rec| {
        (rec["state"] == "idle").then_some(())
    });

    // Answering via a paired Device records `device_id` and names that device to late answerers.
    let home_dev = Home::new();
    let device_id = Ulid::from_u128(0x0195_0000_0000_0000_0000_0000_0000_0042);
    let turn_dev = TurnSpec::new()
        .with_action(approval_action("req-dev-1"))
        .with_action(Action::text(["Done."]));
    FakeClaude::install(&home_dev, &Scenario::claude().with_turn(turn_dev));
    let _steady_dev = home_dev.start(Options {
        requests: Arc::new(AsDevice(device_id)),
        ..home_dev.options()
    });
    let thread_dev = Follower::of_a_new_thread(&home_dev);
    thread_dev.send("Run");
    thread_dev.wait_until("device approval", |items| {
        items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::ApprovalRequest { .. }))
    });
    assert_eq!(
        result(
            &thread_dev.client,
            RequestBody::ApprovalAnswer {
                thread_id: thread_dev.thread_id.clone(),
                request_id: HarnessRequestId::new("req-dev-1"),
                option_id: ApprovalOptionId::new("allow"),
                message: None,
            },
        ),
        ResponseBody::ApprovalAnswered
    );
    let (code, message) = refusal(
        &thread_dev.client,
        RequestBody::ApprovalAnswer {
            thread_id: thread_dev.thread_id.clone(),
            request_id: HarnessRequestId::new("req-dev-1"),
            option_id: ApprovalOptionId::new("deny"),
            message: None,
        },
    );
    assert_eq!(code, ErrorCode::AlreadyAnswered);
    assert!(
        message.contains(&device_id.to_string()),
        "expected device id in error message: {message}"
    );
    let items_dev = thread_dev.wait_for_turns(1);
    let resolved_dev = items_dev
        .iter()
        .find(|item| matches!(item.kind, ItemKind::ApprovalRequest { .. }))
        .unwrap();
    assert_eq!(
        resolved_dev
            .resolution
            .as_ref()
            .unwrap()
            .device_id
            .as_ref()
            .map(|id| id.as_str()),
        Some(device_id.to_string().as_str())
    );
}

#[test]
fn question_validation_refuses_bad_answers_supports_skip_dismiss_and_answering_thread() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(
            TurnSpec::new()
                .with_action(question_action("q-1"))
                .with_action(Action::text(["Answered q-1."])),
        )
        .with_turn(
            TurnSpec::new()
                .with_action(question_action("q-2"))
                .with_action(Action::text(["Dismissed q-2."])),
        );
    FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);

    // Turn 1: validation failures keep question open, then valid answer + skip resolves it.
    thread.send("Deploy");
    let items = thread.wait_until("question q-1", |items| {
        items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::Question { .. }))
    });
    let question = items
        .iter()
        .find(|item| matches!(item.kind, ItemKind::Question { .. }))
        .unwrap();
    let ItemKind::Question {
        request_id,
        prompts,
        blocking,
    } = &question.kind
    else {
        unreachable!();
    };
    assert_eq!(request_id.as_str(), "q-1");
    assert!(*blocking);
    assert_eq!(prompts.len(), 2);
    assert_eq!(
        prompts[0].choices[0].preview.as_deref(),
        Some("```sh\ndev\n```")
    );
    assert_eq!(thread.state(), ThreadState::WaitingOnUser);

    // 1. Missing answer for prompt "2" -> refused.
    let (code, _) = refusal(
        &thread.client,
        RequestBody::QuestionAnswer {
            thread_id: thread.thread_id.clone(),
            request_id: HarnessRequestId::new("q-1"),
            answers: vec![PromptAnswer {
                prompt_id: PromptId::new("1"),
                choices: vec![ChoiceId::new("1")],
                other: None,
            }],
        },
    );
    assert_eq!(code, ErrorCode::InvalidAnswer);

    // 2. Unknown choice id -> refused.
    let (code, _) = refusal(
        &thread.client,
        RequestBody::QuestionAnswer {
            thread_id: thread.thread_id.clone(),
            request_id: HarnessRequestId::new("q-1"),
            answers: vec![
                PromptAnswer {
                    prompt_id: PromptId::new("1"),
                    choices: vec![ChoiceId::new("99")],
                    other: None,
                },
                PromptAnswer {
                    prompt_id: PromptId::new("2"),
                    choices: Vec::new(),
                    other: None,
                },
            ],
        },
    );
    assert_eq!(code, ErrorCode::InvalidAnswer);

    // What is typed is limited in all, whichever prompt it is for.
    let (code, _) = refusal(
        &thread.client,
        RequestBody::QuestionAnswer {
            thread_id: thread.thread_id.clone(),
            request_id: HarnessRequestId::new("q-1"),
            answers: vec![
                PromptAnswer {
                    prompt_id: PromptId::new("1"),
                    choices: Vec::new(),
                    other: Some("short".to_owned()),
                },
                PromptAnswer {
                    prompt_id: PromptId::new("2"),
                    choices: Vec::new(),
                    other: Some("x".repeat(MAX_MESSAGE_LEN)),
                },
            ],
        },
    );
    assert_eq!(code, ErrorCode::InvalidAnswer);

    // 3. Too many choices on single-select prompt "1" -> refused.
    let (code, _) = refusal(
        &thread.client,
        RequestBody::QuestionAnswer {
            thread_id: thread.thread_id.clone(),
            request_id: HarnessRequestId::new("q-1"),
            answers: vec![
                PromptAnswer {
                    prompt_id: PromptId::new("1"),
                    choices: vec![ChoiceId::new("1"), ChoiceId::new("2")],
                    other: None,
                },
                PromptAnswer {
                    prompt_id: PromptId::new("2"),
                    choices: Vec::new(),
                    other: None,
                },
            ],
        },
    );
    assert_eq!(code, ErrorCode::InvalidAnswer);
    assert_eq!(thread.state(), ThreadState::WaitingOnUser);

    // Question is still completely unresolved in the log.
    let current_q = thread
        .items()
        .into_iter()
        .find(|item| matches!(item.kind, ItemKind::Question { .. }))
        .unwrap();
    assert!(current_q.resolution.is_none());

    // Valid answer (prompt 1 selects choice 1; prompt 2 skipped with empty choices and no text).
    let valid_answers = vec![
        PromptAnswer {
            prompt_id: PromptId::new("1"),
            choices: vec![ChoiceId::new("1")],
            other: None,
        },
        PromptAnswer {
            prompt_id: PromptId::new("2"),
            choices: Vec::new(),
            other: None,
        },
    ];
    assert_eq!(
        result(
            &thread.client,
            RequestBody::QuestionAnswer {
                thread_id: thread.thread_id.clone(),
                request_id: HarnessRequestId::new("q-1"),
                answers: valid_answers.clone(),
            },
        ),
        ResponseBody::QuestionAnswered
    );

    // Late answer gets AlreadyAnswered naming who answered.
    let (code, message) = refusal(
        &thread.client,
        RequestBody::QuestionAnswer {
            thread_id: thread.thread_id.clone(),
            request_id: HarnessRequestId::new("q-1"),
            answers: valid_answers.clone(),
        },
    );
    assert_eq!(code, ErrorCode::AlreadyAnswered);
    assert!(message.contains("local client"), "{message}");

    let items = thread.wait_for_turns(1);
    let q1 = items
        .iter()
        .find(|item| {
            matches!(
                &item.kind,
                ItemKind::Question { request_id, .. } if request_id.as_str() == "q-1"
            )
        })
        .unwrap();
    let parsed: QuestionAnswer =
        serde_json::from_value(q1.resolution.as_ref().unwrap().answer.clone()).unwrap();
    assert_eq!(
        parsed,
        QuestionAnswer::Answered {
            answers: valid_answers
        }
    );

    // Turn 2: dismissing a question resolves it as Dismissed and finishes the Turn.
    thread.send("Deploy again");
    thread.wait_until("question q-2", |items| {
        items.iter().any(|item| {
            matches!(
                &item.kind,
                ItemKind::Question { request_id, .. } if request_id.as_str() == "q-2"
            )
        })
    });
    assert_eq!(
        result(
            &thread.client,
            RequestBody::QuestionDismiss {
                thread_id: thread.thread_id.clone(),
                request_id: HarnessRequestId::new("q-2"),
            },
        ),
        ResponseBody::QuestionDismissed
    );
    let items = thread.wait_for_turns(2);
    let q2 = items
        .iter()
        .find(|item| {
            matches!(
                &item.kind,
                ItemKind::Question { request_id, .. } if request_id.as_str() == "q-2"
            )
        })
        .unwrap();
    let parsed: QuestionAnswer =
        serde_json::from_value(q2.resolution.as_ref().unwrap().answer.clone()).unwrap();
    assert_eq!(parsed, QuestionAnswer::Dismissed);
}

/// Requests wrapper that routes `QuestionAnswer` through `threads::answer_question_by_thread`
/// on the first call, simulating an M4 parent Thread answering a Delegated thread's question.
struct FirstQuestionByThread {
    parent_thread: ThreadId,
    used: std::sync::atomic::AtomicBool,
}

impl Requests for FirstQuestionByThread {
    fn check(
        &self,
        body: &RequestBody,
        profiles: &Profiles,
        project_path: Option<&str>,
    ) -> Option<stead_protocol::request::RequestError> {
        SteadyRequests.check(body, profiles, project_path)
    }

    fn apply(
        &self,
        tx: &mut WriteTx<'_>,
        principal: Principal,
        body: RequestBody,
        profiles: &Profiles,
        repo: Option<&str>,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        if let RequestBody::QuestionAnswer {
            thread_id,
            request_id,
            answers,
        } = body
        {
            if !self.used.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return threads::answer_question_by_thread(
                    tx,
                    self.parent_thread.clone(),
                    &thread_id,
                    request_id,
                    answers,
                    profiles,
                    now,
                );
            }
            return threads::answer_question(
                tx, principal, &thread_id, request_id, answers, profiles, now,
            );
        }
        SteadyRequests.apply(tx, principal, body, profiles, repo, now)
    }

    fn answer(
        &self,
        connection: &Connection,
        principal: Principal,
        body: RequestBody,
    ) -> rusqlite::Result<Outcome> {
        SteadyRequests.answer(connection, principal, body)
    }
}

#[test]
fn answering_thread_records_thread_id_does_not_bump_owner_activity_and_blocks_later_answers() {
    let home = Home::new();
    let parent_thread = ThreadId::new("01HF7YAT00PARENTTHREAD0000");
    let turn = TurnSpec::new()
        .with_action(question_action("q-delegated"))
        .with_action(Action::text(["Got parent answer."]))
        .with_action(Action::wait_for_interrupt());
    FakeClaude::install(&home, &Scenario::claude().with_turn(turn));
    let _steady = home.start(Options {
        requests: Arc::new(FirstQuestionByThread {
            parent_thread: parent_thread.clone(),
            used: std::sync::atomic::AtomicBool::new(false),
        }),
        ..home.options()
    });
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Work");
    thread.wait_until("question q-delegated", |items| {
        items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::Question { .. }))
    });
    let updated_before = thread_index_record(&home, &thread.thread_id)["updated_at"]
        .as_str()
        .unwrap()
        .to_owned();
    home.advance_clock(Duration::from_secs(120));

    let answers = vec![
        PromptAnswer {
            prompt_id: PromptId::new("1"),
            choices: vec![ChoiceId::new("1")],
            other: None,
        },
        PromptAnswer {
            prompt_id: PromptId::new("2"),
            choices: Vec::new(),
            other: None,
        },
    ];
    // First answer goes through `answer_question_by_thread`.
    assert_eq!(
        result(
            &thread.client,
            RequestBody::QuestionAnswer {
                thread_id: thread.thread_id.clone(),
                request_id: HarnessRequestId::new("q-delegated"),
                answers: answers.clone(),
            },
        ),
        ResponseBody::QuestionAnswered
    );
    // Second answer (from the local client) gets AlreadyAnswered naming the answering Thread.
    let (code, message) = refusal(
        &thread.client,
        RequestBody::QuestionAnswer {
            thread_id: thread.thread_id.clone(),
            request_id: HarnessRequestId::new("q-delegated"),
            answers,
        },
    );
    assert_eq!(code, ErrorCode::AlreadyAnswered);
    assert!(
        message.contains(parent_thread.as_str()),
        "expected answering Thread in message: {message}"
    );
    // The answer reaches the Harness, whose Turn goes on.
    let items = thread.wait_until("the reply to the answer", |items| {
        shape(items)
            .iter()
            .any(|item| item == "assistant: Got parent answer.")
    });
    let resolved = items
        .iter()
        .find(|item| matches!(item.kind, ItemKind::Question { .. }))
        .unwrap();
    let resolution = resolved.resolution.as_ref().unwrap();
    assert_eq!(resolution.device_id, None);
    assert_eq!(resolution.thread_id, Some(parent_thread));
    // Another Thread's answer isn't something the owner did.
    let record = thread_index_record(&home, &thread.thread_id);
    assert_eq!(record["state"], "working");
    assert_eq!(record["updated_at"], updated_before.as_str());
}

#[test]
fn steady_restart_resurfaces_open_approval_and_question_with_the_same_request_id() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(
            TurnSpec::new()
                .with_action(approval_action("req-restart-1"))
                .with_action(Action::text(["Approved after restart"])),
        )
        .with_turn(
            TurnSpec::new()
                .with_action(question_action("q-restart-2"))
                .with_action(Action::text(["Answered after restart"])),
        );
    FakeClaude::install(&home, &scenario);
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);

    // Turn 1: approval opens, then Steady restarts while holder stays alive.
    thread.send("First");
    thread.wait_until("approval before restart", |items| {
        items.iter().any(|item| {
            matches!(
                &item.kind,
                ItemKind::ApprovalRequest { request_id, .. } if request_id.as_str() == "req-restart-1"
            )
        })
    });
    assert_eq!(thread.state(), ThreadState::WaitingOnUser);
    let thread_id = thread.stop_with(steady);

    let steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id.clone());
    assert_eq!(thread.state(), ThreadState::WaitingOnUser);
    assert_eq!(
        thread_index_record(&home, &thread_id)["state"],
        "waiting_on_user"
    );
    let items = thread.wait_until("approval after restart", |items| !items.is_empty());
    let open_approvals: Vec<&Item> = items
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::ApprovalRequest { .. }))
        .collect();
    assert_eq!(open_approvals.len(), 1, "no duplicate item on restart");
    assert!(open_approvals[0].resolution.is_none());

    assert_eq!(
        result(
            &thread.client,
            RequestBody::ApprovalAnswer {
                thread_id: thread_id.clone(),
                request_id: HarnessRequestId::new("req-restart-1"),
                option_id: ApprovalOptionId::new("allow"),
                message: None,
            },
        ),
        ResponseBody::ApprovalAnswered
    );
    let items = thread.wait_for_turns(1);
    assert!(
        shape(&items)
            .iter()
            .any(|s| s == "assistant: Approved after restart")
    );

    // Turn 2: question opens, then Steady restarts while holder stays alive.
    thread.send("Second");
    thread.wait_until("question before restart", |items| {
        items.iter().any(|item| {
            matches!(
                &item.kind,
                ItemKind::Question { request_id, .. } if request_id.as_str() == "q-restart-2"
            )
        })
    });
    let thread_id = thread.stop_with(steady);

    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id.clone());
    assert_eq!(thread.state(), ThreadState::WaitingOnUser);
    assert_eq!(
        result(
            &thread.client,
            RequestBody::QuestionAnswer {
                thread_id: thread_id.clone(),
                request_id: HarnessRequestId::new("q-restart-2"),
                answers: vec![
                    PromptAnswer {
                        prompt_id: PromptId::new("1"),
                        choices: vec![ChoiceId::new("2")],
                        other: None,
                    },
                    PromptAnswer {
                        prompt_id: PromptId::new("2"),
                        choices: vec![ChoiceId::new("1")],
                        other: None,
                    },
                ],
            },
        ),
        ResponseBody::QuestionAnswered
    );
    let items = thread.wait_for_turns(2);
    assert!(
        shape(&items)
            .iter()
            .any(|s| s == "assistant: Answered after restart")
    );
}

#[test]
fn holder_loss_cancels_open_requests_and_marks_thread_interrupted() {
    let home = Home::new();
    let turn = TurnSpec::new()
        .with_action(approval_action("req-lost-1"))
        .with_action(Action::text(["Unreachable"]));
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(turn));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);

    thread.send("Run dangerous thing");
    thread.wait_until("open approval", |items| {
        items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::ApprovalRequest { .. }))
    });
    assert_eq!(thread.state(), ThreadState::WaitingOnUser);

    // Kill the holder while the approval is open.
    let (holder_pid, _) = claude.launches()[0];
    // SAFETY: kill(2) has no memory effects.
    unsafe { libc::kill(holder_pid, libc::SIGKILL) };

    let items = thread.wait_for_turns(1);
    assert_eq!(
        outcomes(&items),
        [TurnOutcome::Interrupted {
            reason: InterruptReason::HolderLost
        }]
    );
    let approval = items
        .iter()
        .find(|item| matches!(item.kind, ItemKind::ApprovalRequest { .. }))
        .unwrap();
    let resolution = approval
        .resolution
        .as_ref()
        .expect("cancelled on holder loss");
    assert_eq!(resolution.device_id, None);
    let parsed: ApprovalAnswer = serde_json::from_value(resolution.answer.clone()).unwrap();
    assert_eq!(parsed.decision, ApprovalDecision::Cancelled);

    assert_eq!(thread.state(), ThreadState::Interrupted);
    wait_for_thread_index(&home, &thread.thread_id, "interrupted index", |rec| {
        (rec["state"] == "interrupted").then_some(())
    });

    // Answering the cancelled request gets AlreadyAnswered.
    let (code, message) = refusal(
        &thread.client,
        RequestBody::ApprovalAnswer {
            thread_id: thread.thread_id.clone(),
            request_id: HarnessRequestId::new("req-lost-1"),
            option_id: ApprovalOptionId::new("allow"),
            message: None,
        },
    );
    assert_eq!(code, ErrorCode::AlreadyAnswered);
    assert!(message.contains("cancelled"), "{message}");

    // Fresh session resets the sticky Interrupted state back to Idle.
    assert_eq!(
        thread.try_fresh_session(),
        Outcome::Result(ResponseBody::ThreadFreshSessionStarted)
    );
    assert_eq!(thread.state(), ThreadState::Idle);
    wait_for_thread_index(&home, &thread.thread_id, "idle after fresh", |rec| {
        (rec["state"] == "idle").then_some(())
    });
}

#[test]
fn nested_subagents_and_subagent_controls_follow_live_capabilities() {
    let home = Home::new();
    let inner = SubagentSpec {
        task_id: "agent_inner".to_owned(),
        tool_use_id: "toolu_inner".to_owned(),
        description: "Inspect helper".to_owned(),
        subagent_type: Some("Explore".to_owned()),
        prompt: None,
        is_backgrounded: false,
        actions: vec![
            Action::tool_use("toolu_read", "Read", json!({ "file_path": "lib.rs" })),
            Action::tool_result("toolu_read", json!("fn main() {}"), false),
            Action::wait_for_interrupt(),
        ],
        status: "stopped".to_owned(),
        summary: String::new(),
        summary_is_report: false,
        report_message_uuids: Vec::new(),
    };
    let outer = SubagentSpec {
        task_id: "agent_outer".to_owned(),
        tool_use_id: "toolu_outer".to_owned(),
        description: "Explore crate".to_owned(),
        subagent_type: Some("general-purpose".to_owned()),
        prompt: None,
        is_backgrounded: false,
        actions: vec![
            Action::tool_use(
                "toolu_inner",
                "Agent",
                json!({ "description": "Inspect helper" }),
            ),
            Action::Subagent(inner),
            Action::tool_result("toolu_inner", json!("stopped"), false),
        ],
        status: "completed".to_owned(),
        summary: "Outer summary".to_owned(),
        summary_is_report: true,
        report_message_uuids: Vec::new(),
    };
    let turn = TurnSpec::new()
        .with_action(Action::tool_use(
            "toolu_outer",
            "Agent",
            json!({ "description": "Explore crate" }),
        ))
        .with_action(Action::Subagent(outer))
        .with_action(Action::tool_result("toolu_outer", json!("done"), false))
        // Stopping the inner Subagent lets the outer one end, but not the Turn.
        .with_action(Action::wait_for_interrupt());
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(turn));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Research");

    let items = thread.wait_until("nested subagents", |items| {
        items
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::SubagentStarted { .. }))
            .count()
            == 2
    });
    let subagents: Vec<(
        &Item,
        &SubagentId,
        &[stead_protocol::thread_log::HarnessSubagentId],
    )> = items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::SubagentStarted {
                subagent_id,
                harness_ids,
                ..
            } => Some((item, subagent_id, harness_ids.as_slice())),
            _ => None,
        })
        .collect();
    let (outer_item, outer_id, outer_harness_ids) = subagents[0];
    let (inner_item, inner_id, inner_harness_ids) = subagents[1];
    assert_eq!(outer_item.scope, None);
    assert_eq!(inner_item.scope.as_ref(), Some(outer_id));
    assert!(!outer_harness_ids.is_empty());
    assert!(!inner_harness_ids.is_empty());

    // Live capabilities are published on the `thread` Environment index record.
    let caps = wait_for_thread_index(&home, &thread.thread_id, "live capabilities", |rec| {
        let arr = rec["capabilities"].as_array()?;
        (!arr.is_empty()).then(|| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
    });
    assert!(caps.iter().any(|c| c == "stop_subagent"), "{caps:?}");
    assert!(caps.iter().any(|c| c == "background_subagent"), "{caps:?}");
    assert!(!caps.iter().any(|c| c == "steer_subagent"), "{caps:?}");

    // Blank steer text -> InvalidMessage; non-blank on Claude -> UnsupportedCapability.
    let (code, _) = refusal(
        &thread.client,
        RequestBody::SubagentSteer {
            thread_id: thread.thread_id.clone(),
            subagent_id: inner_id.clone(),
            text: "   ".to_owned(),
        },
    );
    assert_eq!(code, ErrorCode::InvalidMessage);
    let (code, _) = refusal(
        &thread.client,
        RequestBody::SubagentSteer {
            thread_id: thread.thread_id.clone(),
            subagent_id: inner_id.clone(),
            text: "Focus on lib.rs".to_owned(),
        },
    );
    assert_eq!(code, ErrorCode::UnsupportedCapability);

    // Background outer Subagent and Stop inner Subagent are forwarded to Claude.
    assert_eq!(
        result(
            &thread.client,
            RequestBody::SubagentBackground {
                thread_id: thread.thread_id.clone(),
                subagent_id: outer_id.clone(),
            },
        ),
        ResponseBody::SubagentBackgroundRequested
    );
    assert_eq!(
        result(
            &thread.client,
            RequestBody::SubagentStop {
                thread_id: thread.thread_id.clone(),
                subagent_id: inner_id.clone(),
            },
        ),
        ResponseBody::SubagentStopRequested
    );
    wait_for("subagent control commands sent", || {
        (claude.was_sent("background_tasks") && claude.was_sent("stop_task")).then_some(())
    });

    // The inner one is stopped, and the outer one ends by itself.
    let ended = [ItemStatus::Completed, ItemStatus::Stopped];
    thread.wait_until("the end of both Subagents", |items| {
        let statuses = items.iter().filter_map(|item| match item.kind {
            ItemKind::SubagentStarted { status, .. } => Some(status),
            _ => None,
        });
        statuses.eq(ended)
    });

    // Interrupt so the Turn finishes, then verify a finished Subagent returns UnknownSubagent.
    thread.interrupt();
    let items = thread.wait_for_turns(1);
    let read_call = items
        .iter()
        .find(|item| matches!(&item.kind, ItemKind::ToolCall { tool_name, .. } if tool_name == "Read"))
        .unwrap();
    assert_eq!(read_call.scope.as_ref(), Some(inner_id));

    let (code, _) = refusal(
        &thread.client,
        RequestBody::SubagentStop {
            thread_id: thread.thread_id.clone(),
            subagent_id: outer_id.clone(),
        },
    );
    assert_eq!(code, ErrorCode::UnknownSubagent);
}

#[test]
fn background_work_stop_harness_turn_cause_and_owner_activity() {
    let home = Home::new();
    let trigger_bg_turn = home.paths().state.join("trigger-bg-turn");
    let exit_script = home.paths().state.join("exit-script");
    let stdin_log = home.paths().state.join("bg-stdin.jsonl");
    let script = format!(
        r#"
while IFS= read -r line; do
    printf '%s\n' "$line" >> "{stdin_log}"
    case "$line" in
        *'"subtype":"initialize"'*)
            req_id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"claude_code_version":"2.1.348","current_permission_mode":"bypassPermissions","capabilities":["stop_task","background_tasks"],"commands":[],"models":[]}}}}}}\n' "$req_id"
            ;;
        *'"subtype":"stop_task"'*)
            req_id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{}}}}}}\n' "$req_id"
            ;;
        *'"subtype":"get_settings"'*)
            req_id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"applied":{{"model":"claude-haiku-5-5","effort":"high"}}}}}}}}\n' "$req_id"
            ;;
        *'"type":"control_request"'*)
            req_id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{}}}}}}\n' "$req_id"
            ;;
        *'"First"'*)
            uuid=$(printf '%s' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
            printf '{{"type":"system","subtype":"init","session_id":"s-bg","claude_code_version":"2.1.348","user_message_uuids":["%s"]}}\n' "$uuid"
            printf '{{"type":"user","uuid":"%s","isReplay":true,"session_id":"s-bg","message":{{"role":"user","content":[{{"type":"text","text":"First"}}]}}}}\n' "$uuid"
            printf '{{"type":"system","subtype":"background_tasks_changed","tasks":[{{"task_id":"bg-1","task_type":"local_bash","description":"cargo check"}},{{"task_id":"bg-2","task_type":"local_bash","description":"run bench"}}]}}\n'
            printf '{{"type":"assistant","uuid":"a1","session_id":"s-bg","message":{{"id":"m1","role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"Started bg"}}],"stop_reason":"end_turn"}}}}\n'
            printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"s-bg","result":"Started bg"}}\n'
            ;;
        *'"Normal while bg"'*)
            uuid=$(printf '%s' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
            printf '{{"type":"system","subtype":"init","session_id":"s-bg","claude_code_version":"2.1.348","user_message_uuids":["%s"]}}\n' "$uuid"
            printf '{{"type":"user","uuid":"%s","isReplay":true,"session_id":"s-bg","message":{{"role":"user","content":[{{"type":"text","text":"Normal while bg"}}]}}}}\n' "$uuid"
            printf '{{"type":"assistant","uuid":"a2","session_id":"s-bg","message":{{"id":"m2","role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"Normal reply"}}],"stop_reason":"end_turn"}}}}\n'
            printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"s-bg","result":"Normal reply"}}\n'
            (
                while [ ! -f "{trigger}" ]; do sleep 0.02; done
                printf '{{"type":"system","subtype":"task_notification","task_id":"bg-2","status":"completed","summary":"bench ok","run_id":"r2"}}\n'
                printf '{{"type":"system","subtype":"background_tasks_changed","tasks":[{{"task_id":"bg-1","task_type":"local_bash","description":"cargo check"}}]}}\n'
                printf '{{"type":"system","subtype":"init","session_id":"s-bg","claude_code_version":"2.1.348","user_message_uuids":[]}}\n'
                printf '{{"type":"assistant","uuid":"a3","session_id":"s-bg","message":{{"id":"m3","role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"Bench finished"}}],"stop_reason":"end_turn"}}}}\n'
                printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"s-bg","result":"Bench finished","origin":{{"kind":"task-notification","runId":"r2"}}}}\n'
                while [ ! -f "{exit_flag}" ]; do sleep 0.02; done
                kill $$ 2>/dev/null || true
            ) &
            ;;
    esac
done
"#,
        stdin_log = stdin_log.display(),
        trigger = trigger_bg_turn.display(),
        exit_flag = exit_script.display(),
    );
    home.install(&script);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);

    // Turn 1 starts two Background work entries and returns Thread to Idle.
    thread.send("First");
    thread.wait_for_turns(1);
    assert_eq!(thread.state(), ThreadState::Idle);
    let rec = wait_for_thread_index(
        &home,
        &thread.thread_id,
        "background work in index",
        |rec| {
            let entries = rec["background_work"]["entries"].as_array()?;
            (rec["state"] == "idle" && entries.len() == 2).then(|| rec.clone())
        },
    );
    let report: BackgroundWorkReport =
        serde_json::from_value(rec["background_work"].clone()).unwrap();
    let BackgroundWorkReport::Reported { entries } = report else {
        panic!("expected Reported: {report:?}");
    };
    assert_eq!(entries[0].id.as_str(), "bg-1");
    assert_eq!(entries[0].kind, BackgroundWorkKind::Command);
    assert_eq!(entries[0].description, "cargo check");

    // Unknown work id is refused; active work id sends `stop_task`.
    let (code, _) = refusal(
        &thread.client,
        RequestBody::BackgroundWorkStop {
            thread_id: thread.thread_id.clone(),
            work_id: BackgroundWorkId::new("bg-missing"),
        },
    );
    assert_eq!(code, ErrorCode::UnknownBackgroundWork);
    assert_eq!(
        result(
            &thread.client,
            RequestBody::BackgroundWorkStop {
                thread_id: thread.thread_id.clone(),
                work_id: BackgroundWorkId::new("bg-1"),
            },
        ),
        ResponseBody::BackgroundWorkStopRequested
    );
    wait_for("stop_task written to harness", || {
        fs::read_to_string(&stdin_log)
            .ok()
            .filter(|s| s.contains("stop_task") && s.contains("bg-1"))
    });

    // Thread is Idle despite Background work, so a message starts a normal Turn.
    thread.send("Normal while bg");
    thread.wait_for_turns(2);
    let updated_after_owner_turn = thread_index_record(&home, &thread.thread_id)["updated_at"]
        .as_str()
        .unwrap()
        .to_owned();

    // Advance clock by 5 minutes and trigger a Harness-started Turn from finished Background work.
    home.advance_clock(Duration::from_secs(300));
    fs::write(&trigger_bg_turn, "").unwrap();
    let items = thread.wait_for_turns(3);

    // Turn 3's `turn_started` records `BackgroundWork` cause with finished entry description.
    let turn_3_started = items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::TurnStarted { cause } => Some(cause),
            _ => None,
        })
        .nth(2)
        .unwrap();
    let TurnCause::BackgroundWork { finished } = turn_3_started else {
        panic!("expected BackgroundWork cause, got {turn_3_started:?}");
    };
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].id.as_str(), "bg-2");
    assert_eq!(finished[0].description, "run bench");

    // Harness-started Turn NEVER advances owner activity (`updated_at` in index or DB).
    let rec_after_bg = wait_for_thread_index(&home, &thread.thread_id, "bg list updated", |rec| {
        let entries = rec["background_work"]["entries"].as_array()?;
        (entries.len() == 1).then(|| rec.clone())
    });
    assert_eq!(
        rec_after_bg["updated_at"].as_str(),
        Some(updated_after_owner_turn.as_str()),
        "Harness-started Turn must not count as owner activity"
    );

    // When the process ends, the Background work list is cleared.
    fs::write(&exit_script, "").unwrap();
    wait_for_thread_index(&home, &thread.thread_id, "cleared background work", |rec| {
        let entries = rec["background_work"]["entries"].as_array()?;
        let caps = rec["capabilities"].as_array()?;
        (entries.is_empty() && caps.is_empty()).then_some(())
    });
}

#[test]
fn thread_index_tracks_titles_commands_usage_limits_projects_and_startup_backfill() {
    let home = Home::new();
    let usage_limit_turn = TurnSpec::new()
        .with_action(Action::RawJson {
            value: json!({
                "type": "system",
                "subtype": "session_title_changed",
                "title": "Harness Suggested Title"
            }),
        })
        .with_action(Action::Commands {
            commands: vec![json!({
                "name": "compact",
                "description": "Compact context"
            })],
        })
        .with_action(Action::RawJson {
            value: json!({
                "type": "assistant",
                "uuid": "a-limit",
                "session_id": "s-limit",
                "api_error_params": {
                    "rate_limit_info": {
                        "status": "rejected",
                        "rateLimitType": "five_hour",
                        "resetsAt": 1735000000
                    }
                },
                "message": {
                    "id": "m-limit",
                    "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [{ "type": "text", "text": "Hit limit" }],
                    "stop_reason": "end_turn"
                }
            }),
        });
    let scenario = Scenario::claude().with_turn(usage_limit_turn);
    FakeClaude::install(&home, &scenario);
    let _steady = home.start(options(&home));

    // 1. Untitled Thread takes Harness title, receives commands, and enters `waiting_for_reset`.
    let untitled = Follower::of_a_new_thread(&home);
    assert_eq!(
        thread_index_record(&home, &untitled.thread_id)["empty"],
        true
    );
    untitled.send("Do work");
    let items = untitled.wait_for_turns(1);
    assert_eq!(outcomes(&items), [TurnOutcome::Failed]);
    assert_eq!(untitled.state(), ThreadState::WaitingForReset);
    let rec = wait_for_thread_index(
        &home,
        &untitled.thread_id,
        "waiting_for_reset index",
        |rec| (rec["state"] == "waiting_for_reset").then(|| rec.clone()),
    );
    assert_eq!(rec["title"], "Harness Suggested Title");
    assert_eq!(rec["empty"], false);
    assert_eq!(rec["resets_at"], "2024-12-24T00:26:40.000Z");
    assert_eq!(rec["commands"][0]["name"], "compact");

    // 2. Thread whose title was set by the user ignores Harness `title_changed`.
    let (client, _) = home.connect();
    let Outcome::Result(ResponseBody::ThreadCreated {
        thread: named_thread,
    }) = outcome(
        &client,
        client.request(RequestBody::ThreadCreate {
            cwd: "/".to_owned(),
            title: Some("User Title".to_owned()),
            options: None,
            workspace: None,
        }),
    )
    else {
        panic!("create failed");
    };
    let named = Follower::follow(client, named_thread.id);
    named.send("Do work");
    named.wait_for_turns(1);
    assert_eq!(named.thread().title.as_deref(), Some("User Title"));
    assert_eq!(
        thread_index_record(&home, &named.thread_id)["title"],
        "User Title"
    );

    // 3. Project linking and unlinking republish `thread` Environment index records.
    let repo = home.paths().state.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let status = ProcessCommand::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(status.success());
    let repo_str = fs::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let (client, _) = home.connect();
    let Outcome::Result(ResponseBody::ThreadCreated {
        thread: repo_thread,
    }) = outcome(
        &client,
        client.request(RequestBody::ThreadCreate {
            cwd: repo_str.clone(),
            title: None,
            options: None,
            workspace: None,
        }),
    )
    else {
        panic!("create in repo failed");
    };
    assert!(
        thread_index_record(&home, &repo_thread.id)
            .get("project_id")
            .is_none()
    );

    let ResponseBody::ProjectAdded { project } = result(
        &client,
        RequestBody::ProjectAdd {
            path: repo_str,
            title: Some("Demo".to_owned()),
        },
    ) else {
        panic!("add project failed");
    };
    wait_for_thread_index(
        &home,
        &repo_thread.id,
        "linked project_id in index",
        |rec| (rec["project_id"] == project.id.as_str()).then_some(()),
    );

    assert_eq!(
        result(
            &client,
            RequestBody::ProjectRemove {
                project_id: project.id,
                force: true,
            },
        ),
        ResponseBody::ProjectRemoved
    );
    wait_for_thread_index(
        &home,
        &repo_thread.id,
        "unlinked project_id in index",
        |rec| rec.get("project_id").is_none().then_some(()),
    );

    // 4. Startup backfill publishes `thread` records for Threads from a pre-M2 database.
    let legacy = Home::new();
    let paths = legacy.paths();
    paths.prepare().unwrap();
    let old_db = Database::open(
        &paths.database(),
        &paths.progress_note(),
        &MIGRATIONS[..9],
        Timestamp::from_unix_millis(0).unwrap(),
        |_| (),
    )
    .unwrap();
    let legacy_id = ThreadId::new("01HF7YAT00LEGACYTHREAD0000");
    old_db
        .write({
            let legacy_id = legacy_id.clone();
            move |tx| {
                tx.execute_batch(&format!(
                    r#"INSERT INTO threads (id, cwd, title, state, profile)
                       VALUES ('{legacy_id}', '/', 'Legacy', '"idle"', 'claude');
                       INSERT INTO harness_sessions (thread_id, session_index, mapping_state)
                       VALUES ('{legacy_id}', 0, '{{}}');"#
                ))
            }
        })
        .unwrap();
    drop(old_db);
    write_script(&legacy.claude(), "exit 0");
    let _legacy_steady = legacy.start(options(&legacy));
    let rec = thread_index_record(&legacy, &legacy_id);
    assert_eq!(rec["title"], "Legacy");
    assert_eq!(rec["state"], "idle");
    assert_eq!(rec["harness"], "claude");
}

#[test]
fn suggested_reply_reaches_client_stays_out_of_log_and_clears_on_send_turn_and_session_change() {
    use std::sync::Mutex;
    use stead_daemon::notifications::NotificationFact;

    let home = Home::new();
    let emit_s2 = home.paths().state.join("emit-s2");
    let emit_turn = home.paths().state.join("emit-turn");
    let emit_turn_s = home.paths().state.join("emit-turn-s");
    let emit_reset = home.paths().state.join("emit-reset");
    let release_t2 = home.paths().state.join("release-t2");
    let exit_flag = home.paths().state.join("exit-flag");
    let script = format!(
        r#"
while IFS= read -r line; do
    case "$line" in
        *'"subtype":"initialize"'*)
            req_id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"claude_code_version":"2.1.348","current_permission_mode":"bypassPermissions","capabilities":[],"commands":[],"models":[]}}}}}}\n' "$req_id"
            ;;
        *'"subtype":"get_settings"'*)
            req_id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"applied":{{"model":"claude-haiku-5-5","effort":"high"}}}}}}}}\n' "$req_id"
            ;;
        *'"type":"control_request"'*)
            req_id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{}}}}}}\n' "$req_id"
            ;;
        *'"First"'*)
            uuid=$(printf '%s' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
            printf '{{"type":"system","subtype":"init","session_id":"s-1","claude_code_version":"2.1.348","user_message_uuids":["%s"]}}\n' "$uuid"
            printf '{{"type":"user","uuid":"%s","isReplay":true,"session_id":"s-1","message":{{"role":"user","content":[{{"type":"text","text":"First"}}]}}}}\n' "$uuid"
            printf '{{"type":"assistant","uuid":"a1","session_id":"s-1","message":{{"id":"m1","role":"assistant","model":"claude-haiku-5-5","content":[{{"type":"text","text":"Done 1"}}],"stop_reason":"end_turn"}}}}\n'
            printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"s-1","result":"Done 1"}}\n'
            printf '{{"type":"prompt_suggestion","suggestion":"First suggestion","uuid":"ps-1","session_id":"s-1"}}\n'
            (
                while [ ! -f "{emit_s2}" ]; do sleep 0.02; done
                printf '{{"type":"prompt_suggestion","suggestion":"Second suggestion","uuid":"ps-2","session_id":"s-1"}}\n'
                printf '{{"type":"prompt_suggestion","suggestion":"Subagent suggestion","parent_tool_use_id":"toolu_sub","uuid":"ps-3","session_id":"s-1"}}\n'
                printf '{{"type":"prompt_suggestion","suggestion":"Agent suggestion","agent_id":"agent-1","uuid":"ps-4","session_id":"s-1"}}\n'
                while [ ! -f "{emit_turn}" ]; do sleep 0.02; done
                printf '{{"type":"system","subtype":"init","session_id":"s-1","claude_code_version":"2.1.348","user_message_uuids":[]}}\n'
                printf '{{"type":"assistant","uuid":"a3","session_id":"s-1","message":{{"id":"m3","role":"assistant","model":"claude-haiku-5-5","content":[{{"type":"text","text":"Auto turn"}}],"stop_reason":"end_turn"}}}}\n'
                printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"s-1","result":"Auto turn"}}\n'
                while [ ! -f "{emit_turn_s}" ]; do sleep 0.02; done
                printf '{{"type":"prompt_suggestion","suggestion":"After auto turn","uuid":"ps-5","session_id":"s-1"}}\n'
                while [ ! -f "{emit_reset}" ]; do sleep 0.02; done
                printf '{{"type":"conversation_reset","new_conversation_id":"ignored"}}\n'
                printf '{{"type":"system","subtype":"init","session_id":"s-2","claude_code_version":"2.1.348","user_message_uuids":[]}}\n'
                while [ ! -f "{exit_flag}" ]; do sleep 0.02; done
                kill $$ 2>/dev/null || true
            ) &
            ;;
        *'"Second"'*)
            uuid=$(printf '%s' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
            while [ ! -f "{release_t2}" ]; do sleep 0.02; done
            printf '{{"type":"system","subtype":"init","session_id":"s-1","claude_code_version":"2.1.348","user_message_uuids":["%s"]}}\n' "$uuid"
            printf '{{"type":"user","uuid":"%s","isReplay":true,"session_id":"s-1","message":{{"role":"user","content":[{{"type":"text","text":"Second"}}]}}}}\n' "$uuid"
            printf '{{"type":"assistant","uuid":"a2","session_id":"s-1","message":{{"id":"m2","role":"assistant","model":"claude-haiku-5-5","content":[{{"type":"text","text":"Done 2"}}],"stop_reason":"end_turn"}}}}\n'
            printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"s-1","result":"Done 2"}}\n'
            printf '{{"type":"prompt_suggestion","suggestion":"Third suggestion","uuid":"ps-6","session_id":"s-1"}}\n'
            ;;
    esac
done
"#,
        emit_s2 = emit_s2.display(),
        emit_turn = emit_turn.display(),
        emit_turn_s = emit_turn_s.display(),
        emit_reset = emit_reset.display(),
        release_t2 = release_t2.display(),
        exit_flag = exit_flag.display(),
    );
    home.install(&script);
    let notifications: Arc<Mutex<Vec<NotificationFact>>> = Arc::new(Mutex::new(Vec::new()));
    let make_options = || Options {
        on_notification_fact: {
            let sink = Arc::clone(&notifications);
            Arc::new(move |fact| sink.lock().unwrap().push(fact))
        },
        ..options(&home)
    };
    let steady = home.start(make_options());
    let thread = Follower::of_a_new_thread(&home);

    // 1. After Turn 1 finishes, `First suggestion` reaches the client on the index record.
    thread.send("First");
    thread.wait_for_turns(1);
    let after_t1 = wait_for_thread_index(&home, &thread.thread_id, "first suggestion", |rec| {
        (rec["suggested_reply"] == "First suggestion").then(|| rec.clone())
    });
    assert_eq!(after_t1["state"], "idle");
    assert!(
        after_t1["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|cap| cap == "suggested_replies"),
        "expected suggested_replies capability: {after_t1}"
    );
    let head_seq_before = after_t1["head_seq"].as_u64().unwrap();
    let updated_at_before = after_t1["updated_at"].clone();

    // 2. A newer suggestion overwrites the previous one; subagent suggestions are dropped;
    //    head_seq, state, updated_at, and notifications remain untouched.
    fs::write(&emit_s2, "").unwrap();
    let after_s2 = wait_for_thread_index(&home, &thread.thread_id, "second suggestion", |rec| {
        (rec["suggested_reply"] == "Second suggestion").then(|| rec.clone())
    });
    assert_eq!(after_s2["state"], "idle");
    assert_eq!(after_s2["head_seq"].as_u64().unwrap(), head_seq_before);
    assert_eq!(after_s2["updated_at"], updated_at_before);
    assert!(
        notifications.lock().unwrap().is_empty(),
        "suggested replies must never trigger notifications: {:?}",
        *notifications.lock().unwrap()
    );

    // 3. Suggestion survives a Steady restart on the same Harness session.
    drop(steady);
    let _steady = home.start(make_options());
    let after_restart = thread_index_record(&home, &thread.thread_id);
    assert_eq!(after_restart["suggested_reply"], "Second suggestion");
    assert_eq!(after_restart["head_seq"].as_u64().unwrap(), head_seq_before);

    // 4. Sending a message clears the suggestion immediately, before the Turn finishes.
    let (client, _) = home.connect();
    let thread = Follower::follow(client, thread.thread_id);
    thread.send("Second");
    wait_for_thread_index(
        &home,
        &thread.thread_id,
        "suggestion cleared on send",
        |rec| rec.get("suggested_reply").is_none().then_some(()),
    );
    fs::write(&release_t2, "").unwrap();
    thread.wait_for_turns(2);
    wait_for_thread_index(&home, &thread.thread_id, "third suggestion", |rec| {
        (rec["suggested_reply"] == "Third suggestion").then_some(())
    });

    // 5. A Harness-started Turn (without sending a user message) clears the suggestion.
    fs::write(&emit_turn, "").unwrap();
    thread.wait_for_turns(3);
    wait_for_thread_index(
        &home,
        &thread.thread_id,
        "suggestion cleared on TurnStarted",
        |rec| rec.get("suggested_reply").is_none().then_some(()),
    );

    // 6. An autonomous Harness session switch (`conversation_reset` + `init`) clears it.
    fs::write(&emit_turn_s, "").unwrap();
    wait_for_thread_index(
        &home,
        &thread.thread_id,
        "suggestion after auto turn",
        |rec| (rec["suggested_reply"] == "After auto turn").then_some(()),
    );
    fs::write(&emit_reset, "").unwrap();
    wait_for_thread_index(
        &home,
        &thread.thread_id,
        "suggestion cleared on session switch",
        |rec| rec.get("suggested_reply").is_none().then_some(()),
    );

    // 7. `thread_fresh_session` clears a pending suggestion immediately.
    let fresh_db_home = Home::new();
    let fresh_script = r#"
while IFS= read -r line; do
    case "$line" in
        *'"subtype":"initialize"'*)
            req_id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
            printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"claude_code_version":"2.1.348","current_permission_mode":"bypassPermissions","capabilities":[],"commands":[],"models":[]}}}\n' "$req_id"
            ;;
        *'"subtype":"get_settings"'*)
            req_id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
            printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"applied":{"model":"claude-haiku-5-5","effort":"high"}}}}\n' "$req_id"
            ;;
        *'"type":"control_request"'*)
            req_id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
            printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$req_id"
            ;;
        *'"Hello"'*)
            uuid=$(printf '%s' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
            printf '{"type":"system","subtype":"init","session_id":"s-fresh-1","claude_code_version":"2.1.348","user_message_uuids":["%s"]}\n' "$uuid"
            printf '{"type":"user","uuid":"%s","isReplay":true,"session_id":"s-fresh-1","message":{"role":"user","content":[{"type":"text","text":"Hello"}]}}\n' "$uuid"
            printf '{"type":"assistant","uuid":"af1","session_id":"s-fresh-1","message":{"id":"mf1","role":"assistant","model":"claude-haiku-5-5","content":[{"type":"text","text":"Hi"}],"stop_reason":"end_turn"}}\n'
            printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"s-fresh-1","result":"Hi"}\n'
            printf '{"type":"prompt_suggestion","suggestion":"Follow up","uuid":"psf1","session_id":"s-fresh-1"}\n'
            ;;
    esac
done
"#;
    fresh_db_home.install(fresh_script);
    let _fresh_steady = fresh_db_home.start(options(&fresh_db_home));
    let fresh_thread = Follower::of_a_new_thread(&fresh_db_home);
    fresh_thread.send("Hello");
    fresh_thread.wait_for_turns(1);
    wait_for_thread_index(
        &fresh_db_home,
        &fresh_thread.thread_id,
        "fresh suggestion",
        |rec| (rec["suggested_reply"] == "Follow up").then_some(()),
    );
    assert_eq!(
        result(
            &fresh_thread.client,
            RequestBody::ThreadFreshSession {
                thread_id: fresh_thread.thread_id.clone(),
            },
        ),
        ResponseBody::ThreadFreshSessionStarted
    );
    wait_for_thread_index(
        &fresh_db_home,
        &fresh_thread.thread_id,
        "suggestion cleared on fresh session",
        |rec| rec.get("suggested_reply").is_none().then_some(()),
    );

    fs::write(&exit_flag, "").unwrap();
}
