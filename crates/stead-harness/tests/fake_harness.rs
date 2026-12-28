//! Contract tests driving real `stead-harness` adapters directly against
//! `stead_fake_harness::run` in-process over `std::io::pipe`.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use stead_fake_harness::{
    AcpConfigSpec, Action, ApprovalSpec, CliOptions, DialogSpec, ModelOptionSpec, PiConfigSpec,
    PlanEntrySpec, Scenario, SessionFlag, SubagentSpec, TurnResultSpec, TurnSpec, TurnUsageSpec,
    read_stdin_log,
};
use stead_harness::acp::AcpAdapter;
use stead_harness::adapter::{Adapter, AdapterOutput, ExitRequest, OutputStream};
use stead_harness::capabilities::{AccessLevel, Capability};
use stead_harness::claude::ClaudeAdapter;
use stead_harness::command::{Command, CommandBody, CommandId};
use stead_harness::event::{
    Anchor, AnchorKind, Event, EventKind, NativeSessionId, SubagentOutcome, ToolCallStatus,
    TurnOutcome,
};
use stead_harness::fake::FakeAdapter;
use stead_harness::launch::{HeadlessLaunchRequest, HeadlessSession};
use stead_harness::model_option::ModelOptionValue;
use stead_harness::pi::PiAdapter;
use stead_harness::request::{ApprovalOptionKind, QuestionAnswer};

const PUMP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
enum TextScope {
    All,
    TopLevel,
    Child,
}

enum PipeMessage {
    Chunk(OutputStream, Vec<u8>),
    Eof(OutputStream),
    ReadError(OutputStream, io::Error),
}

struct Bridge<A: Adapter> {
    adapter: A,
    stdin: Option<io::PipeWriter>,
    rx: Receiver<PipeMessage>,
    fake_thread: Option<JoinHandle<Result<i32, stead_fake_harness::RunError>>>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
    stdout_eof: bool,
    stderr_eof: bool,
    stderr: Vec<u8>,
    events: Vec<Event>,
    exit_requests: Vec<ExitRequest>,
    stdin_broken: bool,
}

fn spawn_pipe_reader(
    mut reader: io::PipeReader,
    stream: OutputStream,
    tx: mpsc::Sender<PipeMessage>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut buf = [0_u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => {
                    let _ = tx.send(PipeMessage::Eof(stream));
                    break;
                }
                Ok(n) => {
                    if tx
                        .send(PipeMessage::Chunk(stream, buf[..n].to_vec()))
                        .is_err()
                    {
                        break;
                    }
                }
                Err(err) => {
                    let _ = tx.send(PipeMessage::ReadError(stream, err));
                    break;
                }
            }
        }
    })
}

impl<A: Adapter> Bridge<A> {
    fn start(
        adapter: A,
        cli: CliOptions,
        scenario: Scenario,
        env: BTreeMap<String, String>,
    ) -> Self {
        let (stdin_rx, stdin_tx) = io::pipe().expect("create stdin pipe");
        let (stdout_rx, stdout_tx) = io::pipe().expect("create stdout pipe");
        let (stderr_rx, stderr_tx) = io::pipe().expect("create stderr pipe");

        let (tx, rx) = mpsc::channel();
        let stdout_thread = spawn_pipe_reader(stdout_rx, OutputStream::Stdout, tx.clone());
        let stderr_thread = spawn_pipe_reader(stderr_rx, OutputStream::Stderr, tx);

        let fake_thread = thread::spawn(move || {
            stead_fake_harness::run(&cli, &scenario, &env, stdin_rx, stdout_tx, stderr_tx)
        });

        let mut bridge = Self {
            adapter,
            stdin: Some(stdin_tx),
            rx,
            fake_thread: Some(fake_thread),
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
            stdout_eof: false,
            stderr_eof: false,
            stderr: Vec::new(),
            events: Vec::new(),
            exit_requests: Vec::new(),
            stdin_broken: false,
        };
        bridge.flush_outputs();
        bridge
    }

    fn flush_outputs(&mut self) {
        for output in self.adapter.drain_outputs() {
            match output {
                AdapterOutput::Event { event } => self.events.push(event),
                AdapterOutput::WriteBytes(write) => {
                    if let Some(stdin) = self.stdin.as_mut() {
                        match stdin.write_all(&write.bytes).and_then(|()| stdin.flush()) {
                            Ok(()) => {}
                            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {
                                self.stdin_broken = true;
                            }
                            Err(err) => panic!("write to fake harness stdin failed: {err}"),
                        }
                    }
                }
                AdapterOutput::RequestExit(req) => self.exit_requests.push(req),
                _ => {}
            }
        }
    }

    fn send(&mut self, command: Command) {
        self.adapter.handle_command(command);
        self.flush_outputs();
    }

    fn timeout_panic(&self, waiting_for: &str) -> ! {
        panic!(
            "timed out waiting for {waiting_for}\nstdout_eof={} stderr_eof={} stdin_broken={}\nevents={:#?}\nstderr={}",
            self.stdout_eof,
            self.stderr_eof,
            self.stdin_broken,
            self.events,
            String::from_utf8_lossy(&self.stderr),
        );
    }

    fn pump_once(&mut self, deadline: Instant, waiting_for: &str) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            self.timeout_panic(waiting_for);
        }
        match self.rx.recv_timeout(remaining) {
            Ok(PipeMessage::Chunk(stream, bytes)) => {
                if stream == OutputStream::Stderr {
                    self.stderr.extend_from_slice(&bytes);
                }
                self.adapter.feed_output(stream, &bytes);
                self.flush_outputs();
            }
            Ok(PipeMessage::Eof(stream)) => {
                match stream {
                    OutputStream::Stdout => self.stdout_eof = true,
                    OutputStream::Stderr => self.stderr_eof = true,
                }
                self.adapter.finish_output(stream);
                self.flush_outputs();
            }
            Ok(PipeMessage::ReadError(stream, err)) => {
                panic!("error reading fake harness {stream:?}: {err}");
            }
            Err(RecvTimeoutError::Timeout) => self.timeout_panic(waiting_for),
            Err(RecvTimeoutError::Disconnected) => {
                self.stdout_eof = true;
                self.stderr_eof = true;
            }
        }
    }

    fn wait_until(&mut self, description: &str, predicate: impl Fn(&[Event]) -> bool) {
        self.flush_outputs();
        let deadline = Instant::now() + PUMP_TIMEOUT;
        while !predicate(&self.events) {
            if self.stdout_eof && self.stderr_eof {
                panic!(
                    "fake harness exited before {description}\nstdin_broken={}\nevents={:#?}\nstderr={}",
                    self.stdin_broken,
                    self.events,
                    String::from_utf8_lossy(&self.stderr),
                );
            }
            self.pump_once(deadline, description);
        }
    }

    fn answer_allow_once(&mut self, expected_title: &str, cmd_id: &str) {
        self.wait_until("ApprovalRequested", |events| {
            events
                .iter()
                .any(|e| matches!(&e.kind, EventKind::ApprovalRequested { .. }))
        });
        let (request_id, option_id) = self
            .events
            .iter()
            .find_map(|e| match &e.kind {
                EventKind::ApprovalRequested {
                    request_id,
                    options,
                    title,
                    ..
                } => {
                    assert_eq!(title, expected_title);
                    let allow = options
                        .iter()
                        .find(|o| o.kind == ApprovalOptionKind::AllowOnce)
                        .expect("AllowOnce option");
                    Some((request_id.clone(), allow.id.clone()))
                }
                _ => None,
            })
            .expect("approval event");
        self.send(Command::new(
            CommandId::new(cmd_id),
            CommandBody::AnswerApproval {
                request_id,
                option_id,
                message: None,
            },
        ));
    }

    fn answer_first_option(&mut self, seen_questions: usize, cmd_id: &str) {
        self.wait_until("QuestionAsked", |events| {
            events
                .iter()
                .filter(|e| matches!(&e.kind, EventKind::QuestionAsked { .. }))
                .count()
                > seen_questions
        });
        let (request_id, question_id, option_id) = self
            .events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::QuestionAsked {
                    request_id,
                    questions,
                    ..
                } => {
                    let q = &questions[0];
                    let opt = &q.options[0];
                    Some((request_id.clone(), q.id.clone(), opt.id.clone()))
                }
                _ => None,
            })
            .nth(seen_questions)
            .expect("question event");
        self.send(Command::new(
            CommandId::new(cmd_id),
            CommandBody::AnswerQuestion {
                request_id,
                answers: vec![QuestionAnswer {
                    question_id,
                    selected: vec![option_id],
                    text: None,
                }],
            },
        ));
    }

    fn interrupt_turn_two(&mut self, prompt_id: &str, prompt: &str, interrupt_id: &str) {
        let prior_finishes = self
            .events
            .iter()
            .filter(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
            .count();
        self.send(Command::prompt_text(CommandId::new(prompt_id), prompt));
        self.wait_until("Turn 2 started", |events| {
            events
                .iter()
                .filter(|e| matches!(&e.kind, EventKind::TurnStarted { .. }))
                .count()
                >= 2
        });
        self.send(Command::interrupt(CommandId::new(interrupt_id)));
        self.wait_until("Turn 2 interrupted", |events| {
            events
                .iter()
                .filter(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
                .count()
                > prior_finishes
        });
        let last_finish = self
            .events
            .iter()
            .rev()
            .find_map(|e| match &e.kind {
                EventKind::TurnFinished { outcome } => Some(outcome.clone()),
                _ => None,
            })
            .expect("TurnFinished outcome");
        assert_eq!(last_finish, TurnOutcome::Interrupted);
    }

    fn finish(mut self) -> (i32, String) {
        drop(self.stdin.take());
        let deadline = Instant::now() + PUMP_TIMEOUT;
        while !(self.stdout_eof && self.stderr_eof) {
            self.pump_once(deadline, "fake harness EOF");
        }
        if let Some(handle) = self.stdout_thread.take() {
            handle.join().expect("stdout reader thread panicked");
        }
        if let Some(handle) = self.stderr_thread.take() {
            handle.join().expect("stderr reader thread panicked");
        }
        assert!(
            self.exit_requests.is_empty(),
            "unexpected RequestExit from adapter: {:?}",
            self.exit_requests
        );
        let exit = self
            .fake_thread
            .take()
            .expect("fake harness thread")
            .join()
            .expect("fake harness thread panicked")
            .expect("stead_fake_harness::run returned error");
        let stderr = String::from_utf8_lossy(&self.stderr).into_owned();
        (exit, stderr)
    }
}

impl<A: Adapter> Drop for Bridge<A> {
    fn drop(&mut self) {
        drop(self.stdin.take());
    }
}

fn assistant_text(events: &[Event], scope: TextScope) -> String {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::AssistantTextDelta { delta, .. } => match scope {
                TextScope::All => Some(delta.as_str()),
                TextScope::TopLevel if e.scope.is_none() => Some(delta.as_str()),
                TextScope::Child if e.scope.is_some() => Some(delta.as_str()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn parse_launch_cli(
    adapter: &impl Adapter,
    request: &HeadlessLaunchRequest,
) -> (CliOptions, BTreeMap<String, String>) {
    let spec = adapter
        .headless_launch_spec(request)
        .expect("build headless launch spec");
    let cli = CliOptions::parse(&spec.args)
        .unwrap_or_else(|err| panic!("CliOptions::parse failed for {:?}: {err}", spec.args));
    (cli, spec.env)
}

fn assert_resumed_turn<A: Adapter>(
    adapter: A,
    request: &HeadlessLaunchRequest,
    scenario: Scenario,
    expected_session_id: &str,
    expected_cli_flag: Option<SessionFlag>,
    prompt: &str,
    expected_reply: &str,
) {
    let (cli, env) = parse_launch_cli(&adapter, request);
    if let Some(flag) = expected_cli_flag {
        assert_eq!(cli.session_flag, flag);
    }
    let mut bridge = Bridge::start(adapter, cli, scenario, env);
    bridge.wait_until("resumed SessionStarted", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::SessionStarted { .. }))
    });
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::SessionStarted { session_id, .. } if session_id.as_str() == expected_session_id
    )));
    bridge.send(Command::prompt_text(CommandId::new("cmd-resume"), prompt));
    bridge.wait_until("resumed Turn finished", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
    });
    assert_eq!(
        assistant_text(&bridge.events, TextScope::All),
        expected_reply
    );
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::TurnFinished {
            outcome: TurnOutcome::Completed
        }
    )));
    assert_eq!(bridge.finish().0, 0);
}

fn approval_action(
    request_id: &str,
    tool_use_id: &str,
    tool_name: &str,
    title: &str,
    command: &str,
) -> Action {
    Action::Approval(ApprovalSpec {
        request_id: Some(request_id.to_owned()),
        tool_use_id: tool_use_id.to_owned(),
        tool_name: tool_name.to_owned(),
        title: Some(title.to_owned()),
        decision_reason: Some("Needs approval".to_owned()),
        input: json!({ "command": command }),
        permission_suggestions: Vec::new(),
        suppress_always_allow_rule: false,
        auto_mode_unchecked: false,
        options: Vec::new(),
        timeout_ms: None,
    })
}

#[test]
fn claude_adapter_round_trips_launch_stream_approvals_questions_interrupt_and_resume() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_file = dir.path().join("claude-state.json");
    let stdin_log = dir.path().join("claude-stdin.jsonl");
    let session_id = "11111111-1111-4111-8111-111111111111";

    let scenario = Scenario {
        state_file: Some(state_file),
        stdin_log: Some(stdin_log.clone()),
        turns: vec![
            TurnSpec::new()
                .expecting_prompt("run checks")
                .with_action(Action::Stderr {
                    text: "claude diag\n".to_owned(),
                })
                .with_action(Action::thinking(["Planning ", "steps"]))
                .with_action(Action::text(["Running ", "bash."]))
                .with_action(Action::tool_use(
                    "toolu_1",
                    "Bash",
                    json!({ "command": "cargo test" }),
                ))
                .with_action(Action::tool_result("toolu_1", json!("ok\n"), false))
                .with_action(approval_action(
                    "req_perm_1",
                    "toolu_perm_1",
                    "Bash",
                    "Run touch",
                    "touch ok",
                ))
                .with_action(Action::Question {
                    request_id: Some("req_ask_1".to_owned()),
                    tool_use_id: "toolu_ask_1".to_owned(),
                    questions: vec![json!({
                        "question": "Which color?",
                        "header": "Color",
                        "multiSelect": false,
                        "options": [
                            { "label": "Red", "description": "Warm" },
                            { "label": "Blue", "description": "Cool" }
                        ]
                    })],
                    timeout_ms: None,
                })
                .with_action(Action::Subagent(SubagentSpec {
                    task_id: "agent_task_1".to_owned(),
                    tool_use_id: "toolu_agent_1".to_owned(),
                    description: "Inspect code".to_owned(),
                    subagent_type: Some("research".to_owned()),
                    prompt: Some("Look around".to_owned()),
                    is_backgrounded: false,
                    actions: vec![Action::text(["Found it."])],
                    status: "completed".to_owned(),
                    summary: "All clear".to_owned(),
                    summary_is_report: false,
                    report_message_uuids: Vec::new(),
                }))
                .with_action(Action::TurnUsage(TurnUsageSpec {
                    model: Some("claude-sonnet-4-6".to_owned()),
                    input_tokens: 100,
                    cache_read_tokens: 20,
                    cache_write_tokens: 5,
                    output_tokens: 30,
                    thought_tokens: 0,
                    total_tokens: None,
                    cost_usd: Some(0.01),
                    context_window: Some(200_000),
                    context_used: Some(155),
                }))
                .with_action(Action::text(["All done."]))
                .with_result(TurnResultSpec::completed(Some("All done."))),
            TurnSpec::new()
                .expecting_prompt("hold open")
                .with_action(Action::WaitForInterrupt { timeout_ms: None }),
        ],
        resume_turns: vec![
            TurnSpec::new()
                .expecting_prompt("after resume")
                .with_action(Action::text(["Resumed reply."]))
                .with_result(TurnResultSpec::completed(Some("Resumed reply."))),
        ],
        ..Scenario::claude()
    };

    let adapter = ClaudeAdapter::new(NativeSessionId::new(session_id));
    let request = HeadlessLaunchRequest::new_session(dir.path())
        .with_session_id(NativeSessionId::new(session_id));
    let (cli, env) = parse_launch_cli(&adapter, &request);
    assert!(cli.print_mode);
    assert!(cli.include_partial_messages);
    assert!(cli.replay_user_messages);
    assert_eq!(
        cli.session_flag,
        SessionFlag::New {
            session_id: session_id.to_owned()
        }
    );

    let mut bridge = Bridge::start(adapter, cli, scenario.clone(), env);
    bridge.send(Command::prompt_text(CommandId::new("cmd-1"), "run checks"));
    bridge.answer_allow_once("Run touch", "cmd-approve");
    bridge.answer_first_option(0, "cmd-answer");
    bridge.wait_until("Claude Turn 1 finished", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
    });

    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::SessionStarted {
            session_id: sid,
            harness_version: Some(_),
            ..
        } if sid.as_str() == session_id
    )));
    assert!(bridge.events.iter().any(
        |e| matches!(&e.kind, EventKind::CommandsChanged { commands } if !commands.is_empty())
    ));
    assert!(bridge.events.iter().any(
        |e| matches!(&e.kind, EventKind::ReasoningDelta { delta, .. } if delta.contains("Planning"))
    ));
    let text = assistant_text(&bridge.events, TextScope::TopLevel);
    assert!(text.contains("Running bash."), "got text={text:?}");
    assert!(text.contains("All done."), "got text={text:?}");
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolCallStarted { call_id, tool_name, .. }
            if call_id.as_str() == "toolu_1" && tool_name == "Bash"
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolCallFinished { call_id, status: ToolCallStatus::Completed, .. }
            if call_id.as_str() == "toolu_1"
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::SubagentStarted { description, .. } if description == "Inspect code"
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::SubagentFinished {
            outcome: SubagentOutcome::Completed,
            ..
        }
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::TurnUsage {
            input_tokens: 100,
            output_tokens: 30,
            ..
        }
    )));
    assert!(bridge.events.iter().any(|e| {
        matches!(&e.kind, EventKind::AssistantMessageFinished { .. })
            && e.scope.is_none()
            && e.anchor
                .as_ref()
                .is_some_and(|a| a.kind == AnchorKind::ClaudeUuid)
    }));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::TurnFinished {
            outcome: TurnOutcome::Completed
        }
    )));

    bridge.interrupt_turn_two("cmd-2", "hold open", "cmd-int");
    let (exit, stderr) = bridge.finish();
    assert_eq!(exit, 0);
    assert!(stderr.contains("claude diag\n"), "got stderr={stderr:?}");

    let logged = read_stdin_log(&stdin_log).expect("read Claude stdin log");
    assert!(logged.iter().any(|entry| {
        entry.request_id.as_deref() == Some("req_perm_1")
            && entry.raw.pointer("/response/response/behavior") == Some(&json!("allow"))
    }));
    assert!(logged.iter().any(|entry| {
        entry.request_id.as_deref() == Some("req_ask_1")
            && entry.raw.pointer("/response/response/behavior") == Some(&json!("allow"))
            && entry
                .raw
                .pointer("/response/response/updatedInput/answers/Which color?")
                == Some(&json!("Red"))
    }));

    assert_resumed_turn(
        ClaudeAdapter::new(NativeSessionId::new(session_id)),
        &HeadlessLaunchRequest::resume(dir.path(), NativeSessionId::new(session_id)),
        scenario,
        session_id,
        Some(SessionFlag::Resume {
            session_id: session_id.to_owned(),
        }),
        "after resume",
        "Resumed reply.",
    );
}

#[test]
fn pi_adapter_round_trips_launch_stream_questions_dialogs_interrupt_and_resume() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("state");
    let state_file = dir.path().join("pi-state.json");
    let stdin_log = dir.path().join("pi-stdin.jsonl");
    let session_id = "00000000-0000-4000-8000-00000000b001";

    let scenario = Scenario {
        session_id: Some(session_id.to_owned()),
        state_file: Some(state_file),
        stdin_log: Some(stdin_log.clone()),
        pi: PiConfigSpec {
            version: "1.10.0".to_owned(),
            provider: "scripted".to_owned(),
            model: "small".to_owned(),
            ..PiConfigSpec::default()
        },
        turns: vec![
            TurnSpec::new()
                .expecting_prompt("run pi")
                .with_action(Action::Stderr {
                    text: "pi diag\n".to_owned(),
                })
                .with_action(Action::thinking(["Thinking ", "hard"]))
                .with_action(Action::text(["Running ", "tool."]))
                .with_action(Action::tool_use(
                    "call_pi_1",
                    "bash",
                    json!({ "command": "echo hi" }),
                ))
                .with_action(Action::ToolOutput {
                    tool_use_id: "call_pi_1".to_owned(),
                    delta: "hi\n".to_owned(),
                })
                .with_action(Action::tool_result("call_pi_1", json!("hi\n"), false))
                .with_action(Action::Question {
                    request_id: Some("req_pi_q1".to_owned()),
                    tool_use_id: "call_pi_q1".to_owned(),
                    questions: vec![json!({
                        "id": "color",
                        "text": "Which color?",
                        "options": [
                            { "id": "red", "label": "Red" },
                            { "id": "blue", "label": "Blue" }
                        ],
                        "required": true
                    })],
                    timeout_ms: None,
                })
                .with_action(Action::Dialog(DialogSpec::Confirm {
                    id: Some("dlg_pi_confirm".to_owned()),
                    title: "Proceed?".to_owned(),
                    message: Some("Continue run".to_owned()),
                    timeout_ms: None,
                }))
                .with_action(Action::TurnUsage(TurnUsageSpec {
                    model: Some("small".to_owned()),
                    input_tokens: 400,
                    cache_read_tokens: 600,
                    cache_write_tokens: 50,
                    output_tokens: 20,
                    thought_tokens: 0,
                    total_tokens: None,
                    cost_usd: Some(0.0025),
                    context_window: Some(200_000),
                    context_used: None,
                }))
                .with_action(Action::text(["Pi done."])),
            TurnSpec::new()
                .expecting_prompt("hold pi")
                .with_action(Action::WaitForInterrupt { timeout_ms: None }),
        ],
        resume_turns: vec![
            TurnSpec::new()
                .expecting_prompt("after pi resume")
                .with_action(Action::text(["Pi resumed."])),
        ],
        ..Scenario::pi()
    };

    let adapter = PiAdapter::new(HeadlessSession::New {
        session_id: Some(NativeSessionId::new(session_id)),
    });
    let request = HeadlessLaunchRequest::new_session(dir.path())
        .with_session_id(NativeSessionId::new(session_id))
        .with_state_dir(&state_dir);
    let (cli, env) = parse_launch_cli(&adapter, &request);
    assert_eq!(cli.mode.as_deref(), Some("rpc"));
    assert_eq!(
        cli.session_flag,
        SessionFlag::New {
            session_id: session_id.to_owned()
        }
    );

    let mut bridge = Bridge::start(adapter, cli, scenario.clone(), env);
    bridge.wait_until("pi SessionStarted", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::SessionStarted { .. }))
    });
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::SessionStarted {
            session_id: sid,
            harness_version: Some(v),
            capabilities,
            ..
        } if sid.as_str() == session_id
            && v == "1.10.0"
            && capabilities.supports(Capability::Resume)
            && capabilities.supports(Capability::Fork)
    )));

    bridge.send(Command::prompt_text(CommandId::new("pi-1"), "run pi"));
    bridge.answer_first_option(0, "pi-answer-q");
    bridge.answer_first_option(1, "pi-answer-confirm");
    bridge.wait_until("pi Turn 1 finished", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
    });

    assert!(bridge.events.iter().any(
        |e| matches!(&e.kind, EventKind::ReasoningDelta { delta, .. } if delta.contains("Thinking"))
    ));
    let text = assistant_text(&bridge.events, TextScope::All);
    assert!(text.contains("Running tool."), "got text={text:?}");
    assert!(text.contains("Pi done."), "got text={text:?}");
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolCallStarted { call_id, tool_name, .. }
            if call_id.as_str() == "call_pi_1" && tool_name == "bash"
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolOutputDelta { call_id, delta }
            if call_id.as_str() == "call_pi_1" && delta == "hi\n"
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolCallFinished { call_id, status: ToolCallStatus::Completed, .. }
            if call_id.as_str() == "call_pi_1"
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::TurnUsage {
            input_tokens: 400,
            cache_read_tokens: 600,
            cache_write_tokens: 50,
            output_tokens: 20,
            ..
        }
    )));
    assert!(bridge.events.iter().any(|e| {
        matches!(
            &e.kind,
            EventKind::TurnFinished {
                outcome: TurnOutcome::Completed
            }
        ) && e
            .anchor
            .as_ref()
            .is_some_and(|a| a.kind == AnchorKind::PiEntryId)
    }));

    bridge.interrupt_turn_two("pi-2", "hold pi", "pi-int");
    let (exit, stderr) = bridge.finish();
    assert_eq!(exit, 0);
    assert!(stderr.contains("pi diag\n"), "got stderr={stderr:?}");

    let logged = read_stdin_log(&stdin_log).expect("read pi stdin log");
    assert!(logged.iter().any(|entry| {
        if entry.request_id.as_deref() != Some("req_pi_q1") {
            return false;
        }
        let Some(raw) = entry.raw.get("value").and_then(Value::as_str) else {
            return false;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
            return false;
        };
        parsed["type"] == "answered"
            && parsed["answers"][0]["question_id"] == "color"
            && parsed["answers"][0]["selected"] == json!(["red"])
    }));
    assert!(logged.iter().any(|entry| {
        entry.request_id.as_deref() == Some("dlg_pi_confirm")
            && entry.raw.get("confirmed") == Some(&json!(true))
    }));

    assert_resumed_turn(
        PiAdapter::new(HeadlessSession::Resume {
            session_id: NativeSessionId::new(session_id),
        }),
        &HeadlessLaunchRequest::resume(dir.path(), NativeSessionId::new(session_id))
            .with_state_dir(&state_dir),
        scenario,
        session_id,
        Some(SessionFlag::Resume {
            session_id: session_id.to_owned(),
        }),
        "after pi resume",
        "Pi resumed.",
    );

    // Verify pi Fork launch flags also parse cleanly through CliOptions::parse.
    let fork_id = "00000000-0000-4000-8000-00000000b002";
    let fork_adapter = PiAdapter::new(HeadlessSession::Fork {
        parent_session_id: NativeSessionId::new(session_id),
        at: Some(Anchor::pi_entry_id("e0000001")),
        session_id: Some(NativeSessionId::new(fork_id)),
    });
    let fork_req = HeadlessLaunchRequest::fork(
        dir.path(),
        NativeSessionId::new(session_id),
        Some(Anchor::pi_entry_id("e0000001")),
    )
    .with_session_id(NativeSessionId::new(fork_id))
    .with_state_dir(&state_dir);
    let (fork_cli, _) = parse_launch_cli(&fork_adapter, &fork_req);
    assert_eq!(fork_cli.fork_from.as_deref(), Some(session_id));
    assert_eq!(
        fork_cli.session_flag,
        SessionFlag::New {
            session_id: fork_id.to_owned()
        }
    );
}

#[test]
fn acp_v1_adapter_round_trips_fallback_open_stream_approval_interrupt_and_resume() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_file = dir.path().join("acp-v1-state.json");
    let stdin_log = dir.path().join("acp-v1-stdin.jsonl");
    let session_id = "sess-acp-v1";

    let scenario = Scenario {
        session_id: Some(session_id.to_owned()),
        state_file: Some(state_file),
        stdin_log: Some(stdin_log.clone()),
        acp: AcpConfigSpec {
            name: "fake-v1".to_owned(),
            title: "Fake V1".to_owned(),
            version: "0.3.0".to_owned(),
            supports_resume: true,
            supports_load: true,
            commands: vec![json!({ "name": "init", "description": "Set up" })],
            ..AcpConfigSpec::default()
        },
        turns: vec![
            TurnSpec::new()
                .expecting_prompt("run acp v1")
                .with_action(Action::Stderr {
                    text: "acp v1 diag\n".to_owned(),
                })
                .with_action(Action::thinking(["Checking ", "v1"]))
                .with_action(Action::Plan {
                    entries: vec![PlanEntrySpec {
                        content: "Run tests".to_owned(),
                        priority: "high".to_owned(),
                        status: "in_progress".to_owned(),
                    }],
                })
                .with_action(Action::Mode {
                    mode_id: "plan".to_owned(),
                })
                .with_action(Action::Commands {
                    commands: vec![json!({ "name": "review", "description": "Review diff" })],
                })
                .with_action(approval_action(
                    "perm-v1-1",
                    "call-v1-1",
                    "shell",
                    "Run cargo test",
                    "cargo test",
                ))
                .with_action(Action::tool_use(
                    "call-v1-1",
                    "shell",
                    json!({ "command": "cargo test" }),
                ))
                .with_action(Action::ToolOutput {
                    tool_use_id: "call-v1-1".to_owned(),
                    delta: "ok\n".to_owned(),
                })
                .with_action(Action::tool_result("call-v1-1", json!("ok\n"), false))
                .with_action(Action::ChildSession {
                    session_id: "child-v1-1".to_owned(),
                    actions: vec![Action::text(["from v1 child"])],
                })
                .with_action(Action::TurnUsage(TurnUsageSpec {
                    model: Some("fake-model-2".to_owned()),
                    input_tokens: 20,
                    cache_read_tokens: 900,
                    cache_write_tokens: 100,
                    output_tokens: 55,
                    thought_tokens: 0,
                    total_tokens: None,
                    cost_usd: Some(0.25),
                    context_window: Some(200_000),
                    context_used: Some(1075),
                }))
                .with_action(Action::text(["V1 ", "done."])),
            TurnSpec::new()
                .expecting_prompt("hold v1")
                // Emit a chunk first so ACP v1 reports TurnStarted before WaitForInterrupt.
                .with_action(Action::text(["Holding..."]))
                .with_action(Action::WaitForInterrupt { timeout_ms: None }),
        ],
        resume_turns: vec![
            TurnSpec::new()
                .expecting_prompt("after v1 resume")
                .with_action(Action::text(["V1 resumed."])),
        ],
        ..Scenario::acp_v1()
    };

    let adapter = AcpAdapter::new(dir.path(), HeadlessSession::New { session_id: None })
        .expect("create ACP v1 adapter");
    let request = HeadlessLaunchRequest::new_session(dir.path()).with_binary("fake-acp");
    let (cli, env) = parse_launch_cli(&adapter, &request);

    let mut bridge = Bridge::start(adapter, cli, scenario.clone(), env);
    bridge.wait_until("ACP v1 SessionStarted", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::SessionStarted { .. }))
    });
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::SessionStarted {
            session_id: sid,
            harness_version: Some(v),
            ..
        } if sid.as_str() == session_id && v == "0.3.0"
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ModeChanged {
            access_level: Some(AccessLevel::Supervised),
            plan_mode: false,
        }
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ModelChanged { model, .. } if model == "fake-model-1"
    )));
    assert!(bridge.events.iter().any(
        |e| matches!(&e.kind, EventKind::CommandsChanged { commands } if !commands.is_empty())
    ));

    bridge.send(Command::new(
        CommandId::new("v1-set-model"),
        CommandBody::SetModel {
            model: "fake-model-2".to_owned(),
        },
    ));
    bridge.wait_until("ACP v1 ModelChanged", |events| {
        events.iter().any(
            |e| matches!(&e.kind, EventKind::ModelChanged { model, .. } if model == "fake-model-2"),
        )
    });

    bridge.send(Command::prompt_text(CommandId::new("v1-1"), "run acp v1"));
    bridge.answer_allow_once("Run cargo test", "v1-approve");
    bridge.wait_until("ACP v1 Turn 1 finished", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
    });

    assert!(bridge.events.iter().any(
        |e| matches!(&e.kind, EventKind::ReasoningDelta { delta, .. } if delta.contains("Checking"))
    ));
    assert!(
        bridge
            .events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::PlanUpdated { .. }))
    );
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ModeChanged {
            access_level: Some(AccessLevel::Supervised),
            plan_mode: true,
        }
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ContextUsage {
            used_tokens: 1075,
            window_tokens: Some(200_000),
        }
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::TurnUsage {
            input_tokens: 20,
            cache_read_tokens: 900,
            cache_write_tokens: 100,
            output_tokens: 55,
            ..
        }
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolCallStarted { call_id, .. } if call_id.as_str() == "call-v1-1"
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolOutputDelta { call_id, delta }
            if call_id.as_str() == "call-v1-1" && delta == "ok\n"
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolCallFinished { call_id, status: ToolCallStatus::Completed, .. }
            if call_id.as_str() == "call-v1-1"
    )));
    assert_eq!(
        assistant_text(&bridge.events, TextScope::TopLevel),
        "V1 done."
    );
    assert_eq!(
        assistant_text(&bridge.events, TextScope::Child),
        "from v1 child"
    );
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::SubagentStarted { subagent, .. } if subagent.as_str() == "child-v1-1"
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::SubagentFinished { subagent, outcome: SubagentOutcome::Completed, .. }
            if subagent.as_str() == "child-v1-1"
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::TurnFinished {
            outcome: TurnOutcome::Completed
        }
    )));

    bridge.interrupt_turn_two("v1-2", "hold v1", "v1-int");
    let (exit, stderr) = bridge.finish();
    assert_eq!(exit, 0);
    assert!(stderr.contains("acp v1 diag\n"), "got stderr={stderr:?}");

    let logged = read_stdin_log(&stdin_log).expect("read ACP v1 stdin log");
    assert!(logged.iter().any(|entry| {
        entry.raw.pointer("/result/outcome/outcome") == Some(&json!("selected"))
            && entry.raw.pointer("/result/outcome/optionId") == Some(&json!("allow_once"))
    }));

    assert_resumed_turn(
        AcpAdapter::new(
            dir.path(),
            HeadlessSession::Resume {
                session_id: NativeSessionId::new(session_id),
            },
        )
        .expect("create resumed ACP v1 adapter"),
        &HeadlessLaunchRequest::resume(dir.path(), NativeSessionId::new(session_id))
            .with_binary("fake-acp"),
        scenario,
        session_id,
        None,
        "after v1 resume",
        "V1 resumed.",
    );
}

#[test]
fn acp_v2_adapter_round_trips_config_options_stream_approval_interrupt_and_resume() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_file = dir.path().join("acp-v2-state.json");
    let stdin_log = dir.path().join("acp-v2-stdin.jsonl");
    let session_id = "sess-acp-v2";

    let scenario = Scenario {
        session_id: Some(session_id.to_owned()),
        state_file: Some(state_file),
        stdin_log: Some(stdin_log.clone()),
        acp: AcpConfigSpec {
            name: "fake-v2".to_owned(),
            title: "Fake V2".to_owned(),
            version: "2.0.0".to_owned(),
            supports_resume: true,
            supports_load: true,
            commands: vec![json!({ "type": "command", "name": "init", "description": "Set up" })],
            ..AcpConfigSpec::default()
        },
        turns: vec![
            TurnSpec::new()
                .expecting_prompt("run acp v2")
                .with_action(Action::Stderr {
                    text: "acp v2 diag\n".to_owned(),
                })
                .with_action(Action::thinking(["Checking ", "v2"]))
                .with_action(Action::Plan {
                    entries: vec![PlanEntrySpec {
                        content: "Run tests".to_owned(),
                        priority: "high".to_owned(),
                        status: "in_progress".to_owned(),
                    }],
                })
                .with_action(Action::Mode {
                    mode_id: "plan".to_owned(),
                })
                .with_action(Action::Commands {
                    commands: vec![
                        json!({ "type": "command", "name": "deploy", "description": "Deploy" }),
                    ],
                })
                .with_action(approval_action(
                    "perm-v2-1",
                    "call-v2-1",
                    "shell",
                    "Run ls",
                    "ls",
                ))
                .with_action(Action::tool_use(
                    "call-v2-1",
                    "shell",
                    json!({ "command": "ls" }),
                ))
                .with_action(Action::ToolOutput {
                    tool_use_id: "call-v2-1".to_owned(),
                    delta: "src\n".to_owned(),
                })
                .with_action(Action::tool_result("call-v2-1", json!("src\n"), false))
                .with_action(Action::ChildSession {
                    session_id: "child-v2-1".to_owned(),
                    actions: vec![Action::text(["from v2 child"])],
                })
                .with_action(Action::TurnUsage(TurnUsageSpec {
                    model: Some("fake-model-2".to_owned()),
                    input_tokens: 30,
                    cache_read_tokens: 100,
                    cache_write_tokens: 10,
                    output_tokens: 40,
                    thought_tokens: 5,
                    total_tokens: None,
                    cost_usd: Some(0.15),
                    context_window: Some(200_000),
                    context_used: Some(185),
                }))
                .with_action(Action::text(["V2 ", "done."])),
            TurnSpec::new()
                .expecting_prompt("hold v2")
                .with_action(Action::WaitForInterrupt { timeout_ms: None }),
        ],
        resume_turns: vec![
            TurnSpec::new()
                .expecting_prompt("after v2 resume")
                .with_action(Action::text(["V2 resumed."])),
        ],
        ..Scenario::acp_v2()
    };

    let adapter = AcpAdapter::new(dir.path(), HeadlessSession::New { session_id: None })
        .expect("create ACP v2 adapter");
    let request = HeadlessLaunchRequest::new_session(dir.path()).with_binary("fake-acp");
    let (cli, env) = parse_launch_cli(&adapter, &request);

    let mut bridge = Bridge::start(adapter, cli, scenario.clone(), env);
    bridge.wait_until("ACP v2 SessionStarted", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::SessionStarted { .. }))
    });
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::SessionStarted {
            session_id: sid,
            harness_version: Some(v),
            ..
        } if sid.as_str() == session_id && v == "2.0.0"
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ModeChanged {
            access_level: Some(AccessLevel::Supervised),
            plan_mode: false,
        }
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ModelChanged { model, .. } if model == "fake-model-1"
    )));
    assert!(bridge.events.iter().any(
        |e| matches!(&e.kind, EventKind::CommandsChanged { commands } if !commands.is_empty())
    ));

    bridge.send(Command::new(
        CommandId::new("v2-set-model"),
        CommandBody::SetModel {
            model: "fake-model-2".to_owned(),
        },
    ));
    bridge.wait_until("ACP v2 ModelChanged", |events| {
        events.iter().any(
            |e| matches!(&e.kind, EventKind::ModelChanged { model, .. } if model == "fake-model-2"),
        )
    });

    bridge.send(Command::prompt_text(CommandId::new("v2-1"), "run acp v2"));
    bridge.answer_allow_once("Run ls", "v2-approve");
    bridge.wait_until("ACP v2 Turn 1 finished", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
    });

    assert!(bridge.events.iter().any(
        |e| matches!(&e.kind, EventKind::ReasoningDelta { delta, .. } if delta.contains("Checking"))
    ));
    assert!(
        bridge
            .events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::PlanUpdated { .. }))
    );
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolCallStarted { call_id, .. } if call_id.as_str() == "call-v2-1"
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolOutputDelta { call_id, delta }
            if call_id.as_str() == "call-v2-1" && delta == "src\n"
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolCallFinished { call_id, status: ToolCallStatus::Completed, .. }
            if call_id.as_str() == "call-v2-1"
    )));
    assert_eq!(
        assistant_text(&bridge.events, TextScope::TopLevel),
        "V2 done."
    );
    assert_eq!(
        assistant_text(&bridge.events, TextScope::Child),
        "from v2 child"
    );
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::SubagentStarted { subagent, .. } if subagent.as_str() == "child-v2-1"
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::SubagentFinished { subagent, outcome: SubagentOutcome::Completed, .. }
            if subagent.as_str() == "child-v2-1"
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::TurnUsage {
            input_tokens: 30,
            cache_read_tokens: 100,
            cache_write_tokens: 10,
            output_tokens: 45,
            ..
        }
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ModeChanged {
            access_level: Some(AccessLevel::Supervised),
            plan_mode: true,
        }
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ContextUsage {
            used_tokens: 185,
            window_tokens: Some(200_000),
        }
    )));
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::TurnFinished {
            outcome: TurnOutcome::Completed
        }
    )));

    bridge.interrupt_turn_two("v2-2", "hold v2", "v2-int");
    let (exit, stderr) = bridge.finish();
    assert_eq!(exit, 0);
    assert!(stderr.contains("acp v2 diag\n"), "got stderr={stderr:?}");

    let logged = read_stdin_log(&stdin_log).expect("read ACP v2 stdin log");
    assert!(logged.iter().any(|entry| {
        entry.raw.pointer("/result/outcome/outcome") == Some(&json!("selected"))
            && entry.raw.pointer("/result/outcome/optionId") == Some(&json!("allow_once"))
    }));

    assert_resumed_turn(
        AcpAdapter::new(
            dir.path(),
            HeadlessSession::Resume {
                session_id: NativeSessionId::new(session_id),
            },
        )
        .expect("create resumed ACP v2 adapter"),
        &HeadlessLaunchRequest::resume(dir.path(), NativeSessionId::new(session_id))
            .with_binary("fake-acp"),
        scenario,
        session_id,
        None,
        "after v2 resume",
        "V2 resumed.",
    );
}

/// Each list of model options that was reported, as `<id>=<value in force>`.
fn reported_options(events: &[Event]) -> Vec<Vec<String>> {
    let lists = events.iter().filter_map(|event| match &event.kind {
        EventKind::ModelOptionsChanged { options } => Some(options),
        _ => None,
    });
    lists
        .map(|options| {
            let options = options.iter();
            options
                .map(|it| format!("{}={}", it.option.id, json!(it.value)))
                .collect()
        })
        .collect()
}

#[test]
fn the_fake_harness_offers_model_options_and_takes_them_live_or_at_launch() {
    let dir = tempfile::tempdir().unwrap();
    let session_id = NativeSessionId::new("11111111-1111-4111-8111-111111111111");
    let fast = || ModelOptionSpec::switch("fast").in_category("speed");
    let style = || ModelOptionSpec::choice("style", &["plain", "true"]);
    let scenario = Scenario::claude()
        .with_model_options("", vec![fast(), style()])
        .with_model_options("small", vec![style()]);
    let set = |id: &str, option: &str, value: ModelOptionValue| {
        let option = option.to_owned();
        let body = CommandBody::SetModelOption { option, value };
        Command::new(CommandId::new(id), body)
    };
    let text = |text: &str| ModelOptionValue::Choice(text.to_owned());
    let on = ModelOptionValue::Switch(true);

    let request = HeadlessLaunchRequest::new_session(dir.path());
    let adapter = FakeAdapter::new("fake", session_id.clone()).unwrap();
    assert!(!adapter.launch_settings().model_options);
    let (cli, env) = parse_launch_cli(&adapter, &request);
    let mut bridge = Bridge::start(adapter, cli, scenario.clone(), env);
    bridge.send(set("c-1", "fast", on.clone()));
    bridge.send(set("c-2", "style", text("fancy")));
    bridge.send(set("c-3", "style", text("true")));
    let model = "small".to_owned();
    bridge.send(Command::new(
        CommandId::new("c-4"),
        CommandBody::SetModel { model },
    ));
    bridge.wait_until("the options of the other model", |events| {
        reported_options(events).len() == 5
    });
    let can_set = |event: &Event| {
        matches!(&event.kind, EventKind::SessionStarted { capabilities, .. }
            if capabilities.supports(Capability::SetModelOption))
    };
    assert!(bridge.events.iter().any(can_set));
    assert_eq!(
        reported_options(&bridge.events),
        [
            vec!["fast=false", "style=\"plain\""],
            vec!["fast=true", "style=\"plain\""],
            // It refused the value that isn't one.
            vec!["fast=true", "style=\"plain\""],
            vec!["fast=true", "style=\"true\""],
            vec!["style=\"true\""],
        ]
    );
    let position = |found: fn(&EventKind) -> bool| {
        let mut events = bridge.events.iter();
        events.rposition(|event| found(&event.kind)).unwrap()
    };
    let refused =
        |kind: &EventKind| matches!(kind, EventKind::Notice { text, .. } if text.contains("fancy"));
    assert!(bridge.events.iter().any(|event| refused(&event.kind)));
    // Steady tells by this which model the options are of.
    assert!(
        position(|kind| matches!(kind, EventKind::ModelChanged { .. }))
            < position(|kind| matches!(kind, EventKind::ModelOptionsChanged { .. }))
    );
    bridge.finish();

    let adapter = FakeAdapter::new("fake-launch", session_id).unwrap();
    let request = HeadlessLaunchRequest {
        model_options: [("fast".to_owned(), on), ("style".to_owned(), text("true"))].into(),
        ..request
    };
    let (cli, env) = parse_launch_cli(&adapter, &request);
    let mut bridge = Bridge::start(adapter, cli, scenario, env);
    bridge.wait_until("the options", |events| !reported_options(events).is_empty());
    assert_eq!(
        reported_options(&bridge.events),
        [["fast=true", "style=\"true\""]]
    );
    bridge.finish();
}
