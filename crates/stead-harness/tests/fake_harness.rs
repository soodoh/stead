//! Contract tests driving real `stead-harness` adapters directly against
//! `stead_fake_harness::run` in-process over `std::io::pipe`.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::json;
use stead_fake_harness::{
    AcpConfigSpec, Action, ApprovalSpec, CliOptions, PiConfigSpec, PlanEntrySpec, Scenario,
    SessionFlag, SubagentSpec, TurnResultSpec, TurnSpec, TurnUsageSpec,
};
use stead_harness::acp::AcpAdapter;
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream};
use stead_harness::capabilities::{AccessLevel, Capability};
use stead_harness::claude::ClaudeAdapter;
use stead_harness::command::{Command, CommandBody, CommandId};
use stead_harness::event::{
    Anchor, AnchorKind, Event, EventKind, NativeSessionId, SubagentOutcome, ToolCallStatus,
    TurnOutcome,
};
use stead_harness::launch::{HeadlessLaunchRequest, HeadlessSession};
use stead_harness::pi::PiAdapter;
use stead_harness::request::{ApprovalOptionKind, OptionId, QuestionAnswer, RequestId};

const PUMP_TIMEOUT: Duration = Duration::from_secs(10);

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
    exit_requests: Vec<(String, bool)>,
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
                AdapterOutput::RequestExit(req) => {
                    self.exit_requests.push((req.reason, req.force));
                }
                _ => {}
            }
        }
    }

    fn send(&mut self, command: Command) {
        self.adapter.handle_command(command);
        self.flush_outputs();
    }

    fn pump_once(&mut self, deadline: Instant, waiting_for: &str) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!(
                "timed out waiting for {waiting_for}\nstdout_eof={} stderr_eof={} stdin_broken={}\nevents={:#?}\nstderr={}",
                self.stdout_eof,
                self.stderr_eof,
                self.stdin_broken,
                self.events,
                String::from_utf8_lossy(&self.stderr),
            );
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
            Err(RecvTimeoutError::Timeout) => {
                panic!(
                    "timed out waiting for {waiting_for}\nstdout_eof={} stderr_eof={} stdin_broken={}\nevents={:#?}\nstderr={}",
                    self.stdout_eof,
                    self.stderr_eof,
                    self.stdin_broken,
                    self.events,
                    String::from_utf8_lossy(&self.stderr),
                );
            }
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

    fn finish(mut self) -> i32 {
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
        self.fake_thread
            .take()
            .expect("fake harness thread")
            .join()
            .expect("fake harness thread panicked")
            .expect("stead_fake_harness::run returned error")
    }
}

impl<A: Adapter> Drop for Bridge<A> {
    fn drop(&mut self) {
        drop(self.stdin.take());
    }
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

#[test]
fn claude_adapter_round_trips_launch_stream_approvals_questions_interrupt_and_resume() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_file = dir.path().join("claude-state.json");
    let session_id = "11111111-1111-4111-8111-111111111111";

    // Session 1: initialize, stream thinking/text/tool_use/tool_result/subagent/usage,
    // approval, question, then a second turn interrupted mid-stream.
    let scenario = Scenario {
        state_file: Some(state_file.clone()),
        turns: vec![
            TurnSpec::new()
                .expecting_prompt("run checks")
                .with_action(Action::thinking(["Planning ", "steps"]))
                .with_action(Action::text(["Running ", "bash."]))
                .with_action(Action::tool_use(
                    "toolu_1",
                    "Bash",
                    json!({ "command": "cargo test" }),
                ))
                .with_action(Action::tool_result("toolu_1", json!("ok\n"), false))
                .with_action(Action::Approval(ApprovalSpec {
                    request_id: Some("req_perm_1".to_owned()),
                    tool_use_id: "toolu_perm_1".to_owned(),
                    tool_name: "Bash".to_owned(),
                    title: Some("Run touch".to_owned()),
                    decision_reason: Some("Needs approval".to_owned()),
                    input: json!({ "command": "touch ok" }),
                    permission_suggestions: Vec::new(),
                    suppress_always_allow_rule: false,
                    auto_mode_unchecked: false,
                    options: Vec::new(),
                    timeout_ms: Some(5_000),
                }))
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
                    timeout_ms: Some(5_000),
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
                .with_action(Action::WaitForInterrupt {
                    timeout_ms: Some(5_000),
                }),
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

    // Send prompt; Claude emits SessionStarted and CommandsChanged alongside Turn 1.
    bridge.send(Command::prompt_text(CommandId::new("cmd-1"), "run checks"));

    // Wait for approval request and allow once.
    bridge.wait_until("Claude ApprovalRequested", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::ApprovalRequested { .. }))
    });
    let (perm_id, allow_option): (RequestId, OptionId) = bridge
        .events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ApprovalRequested {
                request_id,
                options,
                title,
                ..
            } => {
                assert_eq!(title, "Run touch");
                let allow = options
                    .iter()
                    .find(|o| o.kind == ApprovalOptionKind::AllowOnce)
                    .expect("AllowOnce option");
                Some((request_id.clone(), allow.id.clone()))
            }
            _ => None,
        })
        .expect("approval event");
    bridge.send(Command::new(
        CommandId::new("cmd-approve"),
        CommandBody::AnswerApproval {
            request_id: perm_id,
            option_id: allow_option,
            message: None,
        },
    ));

    // Wait for question request and answer with first option.
    bridge.wait_until("Claude QuestionAsked", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::QuestionAsked { .. }))
    });
    let (ask_id, q_id, opt_id) = bridge
        .events
        .iter()
        .find_map(|e| match &e.kind {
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
        .expect("question event");
    bridge.send(Command::new(
        CommandId::new("cmd-answer"),
        CommandBody::AnswerQuestion {
            request_id: ask_id,
            answers: vec![QuestionAnswer {
                question_id: q_id,
                selected: vec![opt_id],
                text: None,
            }],
        },
    ));

    // Wait for Turn 1 completion.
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
    let text: String = bridge
        .events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::AssistantTextDelta { delta, .. } if e.scope.is_none() => {
                Some(delta.as_str())
            }
            _ => None,
        })
        .collect();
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

    // Turn 2: interrupt mid-turn.
    let prior_finishes = bridge
        .events
        .iter()
        .filter(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
        .count();
    bridge.send(Command::prompt_text(CommandId::new("cmd-2"), "hold open"));
    bridge.wait_until("Claude Turn 2 started", |events| {
        events
            .iter()
            .filter(|e| matches!(&e.kind, EventKind::TurnStarted { .. }))
            .count()
            >= 2
    });
    bridge.send(Command::interrupt(CommandId::new("cmd-int")));
    bridge.wait_until("Claude Turn 2 interrupted", |events| {
        events
            .iter()
            .filter(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
            .count()
            > prior_finishes
    });
    let last_finish = bridge
        .events
        .iter()
        .rev()
        .find_map(|e| match &e.kind {
            EventKind::TurnFinished { outcome } => Some(outcome.clone()),
            _ => None,
        })
        .expect("TurnFinished outcome");
    assert_eq!(last_finish, TurnOutcome::Interrupted);
    assert_eq!(bridge.finish(), 0);

    // Session 2: resume using real HeadlessLaunchRequest::resume flags.
    let resume_adapter = ClaudeAdapter::new(NativeSessionId::new(session_id));
    let resume_req = HeadlessLaunchRequest::resume(dir.path(), NativeSessionId::new(session_id));
    let (resume_cli, resume_env) = parse_launch_cli(&resume_adapter, &resume_req);
    assert_eq!(
        resume_cli.session_flag,
        SessionFlag::Resume {
            session_id: session_id.to_owned()
        }
    );
    let mut resume_bridge = Bridge::start(resume_adapter, resume_cli, scenario, resume_env);
    resume_bridge.send(Command::prompt_text(
        CommandId::new("cmd-resume"),
        "after resume",
    ));
    resume_bridge.wait_until("Claude resume Turn finished", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
    });
    let resumed_text: String = resume_bridge
        .events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::AssistantTextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(resumed_text, "Resumed reply.");
    assert!(resume_bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::TurnFinished {
            outcome: TurnOutcome::Completed
        }
    )));
    assert_eq!(resume_bridge.finish(), 0);
}

#[test]
fn pi_adapter_round_trips_launch_stream_questions_interrupt_and_resume() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("state");
    let state_file = dir.path().join("pi-state.json");
    let session_id = "00000000-0000-4000-8000-00000000b001";

    let scenario = Scenario {
        session_id: Some(session_id.to_owned()),
        state_file: Some(state_file),
        pi: PiConfigSpec {
            version: "1.10.0".to_owned(),
            provider: "scripted".to_owned(),
            model: "small".to_owned(),
            ..PiConfigSpec::default()
        },
        turns: vec![
            TurnSpec::new()
                .expecting_prompt("run pi")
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
                    timeout_ms: Some(5_000),
                })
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
                .with_action(Action::WaitForInterrupt {
                    timeout_ms: Some(5_000),
                }),
        ],
        resume_turns: vec![
            TurnSpec::new()
                .expecting_prompt("after pi resume")
                .with_action(Action::text(["Pi resumed."])),
        ],
        ..Scenario::pi()
    };

    let new_session = HeadlessSession::New {
        session_id: Some(NativeSessionId::new(session_id)),
    };
    let adapter = PiAdapter::new(new_session);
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
    bridge.wait_until("pi QuestionAsked", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::QuestionAsked { .. }))
    });
    let (ask_id, q_id, opt_id) = bridge
        .events
        .iter()
        .find_map(|e| match &e.kind {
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
        .expect("pi question event");
    bridge.send(Command::new(
        CommandId::new("pi-answer"),
        CommandBody::AnswerQuestion {
            request_id: ask_id,
            answers: vec![QuestionAnswer {
                question_id: q_id,
                selected: vec![opt_id],
                text: None,
            }],
        },
    ));

    bridge.wait_until("pi Turn 1 finished", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
    });

    assert!(bridge.events.iter().any(
        |e| matches!(&e.kind, EventKind::ReasoningDelta { delta, .. } if delta.contains("Thinking"))
    ));
    let text: String = bridge
        .events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::AssistantTextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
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

    // Turn 2: interrupt mid-turn.
    let prior_finishes = bridge
        .events
        .iter()
        .filter(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
        .count();
    bridge.send(Command::prompt_text(CommandId::new("pi-2"), "hold pi"));
    bridge.wait_until("pi Turn 2 started", |events| {
        events
            .iter()
            .filter(|e| matches!(&e.kind, EventKind::TurnStarted { .. }))
            .count()
            >= 2
    });
    bridge.send(Command::interrupt(CommandId::new("pi-int")));
    bridge.wait_until("pi Turn 2 interrupted", |events| {
        events
            .iter()
            .filter(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
            .count()
            > prior_finishes
    });
    let last_finish = bridge
        .events
        .iter()
        .rev()
        .find_map(|e| match &e.kind {
            EventKind::TurnFinished { outcome } => Some(outcome.clone()),
            _ => None,
        })
        .expect("pi TurnFinished outcome");
    assert_eq!(last_finish, TurnOutcome::Interrupted);
    assert_eq!(bridge.finish(), 0);

    // Session 2: resume using real HeadlessLaunchRequest::resume flags (`--session`).
    let resume_session = HeadlessSession::Resume {
        session_id: NativeSessionId::new(session_id),
    };
    let resume_adapter = PiAdapter::new(resume_session);
    let resume_req = HeadlessLaunchRequest::resume(dir.path(), NativeSessionId::new(session_id))
        .with_state_dir(&state_dir);
    let (resume_cli, resume_env) = parse_launch_cli(&resume_adapter, &resume_req);
    assert_eq!(
        resume_cli.session_flag,
        SessionFlag::Resume {
            session_id: session_id.to_owned()
        }
    );
    let mut resume_bridge = Bridge::start(resume_adapter, resume_cli, scenario, resume_env);
    resume_bridge.wait_until("pi resumed SessionStarted", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::SessionStarted { .. }))
    });
    resume_bridge.send(Command::prompt_text(
        CommandId::new("pi-resume"),
        "after pi resume",
    ));
    resume_bridge.wait_until("pi resume Turn finished", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
    });
    let resumed_text: String = resume_bridge
        .events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::AssistantTextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(resumed_text, "Pi resumed.");
    assert_eq!(resume_bridge.finish(), 0);

    // Verify pi Fork launch flags also parse cleanly through CliOptions::parse.
    let fork_id = "00000000-0000-4000-8000-00000000b002";
    let fork_session = HeadlessSession::Fork {
        parent_session_id: NativeSessionId::new(session_id),
        at: Some(Anchor::pi_entry_id("e0000001")),
        session_id: Some(NativeSessionId::new(fork_id)),
    };
    let fork_adapter = PiAdapter::new(fork_session);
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
    let session_id = "sess-acp-v1";

    let scenario = Scenario {
        session_id: Some(session_id.to_owned()),
        state_file: Some(state_file),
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
                .with_action(Action::Model {
                    model_id: "fake-model-2".to_owned(),
                })
                .with_action(Action::Commands {
                    commands: vec![json!({ "name": "review", "description": "Review diff" })],
                })
                .with_action(Action::Approval(ApprovalSpec {
                    request_id: Some("perm-v1-1".to_owned()),
                    tool_use_id: "call-v1-1".to_owned(),
                    tool_name: "shell".to_owned(),
                    title: Some("Run cargo test".to_owned()),
                    decision_reason: None,
                    input: json!({ "command": "cargo test" }),
                    permission_suggestions: Vec::new(),
                    suppress_always_allow_rule: false,
                    auto_mode_unchecked: false,
                    options: Vec::new(),
                    timeout_ms: Some(5_000),
                }))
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
                .with_action(Action::text(["Holding..."]))
                .with_action(Action::WaitForInterrupt {
                    timeout_ms: Some(5_000),
                }),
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
        EventKind::ModelChanged { model, .. } if model == "fake-model-1"
    )));
    assert!(bridge.events.iter().any(
        |e| matches!(&e.kind, EventKind::CommandsChanged { commands } if !commands.is_empty())
    ));

    bridge.send(Command::prompt_text(CommandId::new("v1-1"), "run acp v1"));
    bridge.wait_until("ACP v1 ApprovalRequested", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::ApprovalRequested { .. }))
    });
    let (perm_id, allow_option) = bridge
        .events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ApprovalRequested {
                request_id,
                options,
                title,
                ..
            } => {
                assert_eq!(title, "Run cargo test");
                let allow = options
                    .iter()
                    .find(|o| o.kind == ApprovalOptionKind::AllowOnce)
                    .expect("AllowOnce option");
                Some((request_id.clone(), allow.id.clone()))
            }
            _ => None,
        })
        .expect("ACP v1 approval event");
    bridge.send(Command::new(
        CommandId::new("v1-approve"),
        CommandBody::AnswerApproval {
            request_id: perm_id,
            option_id: allow_option,
            message: None,
        },
    ));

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
        EventKind::ModelChanged { model, .. } if model == "fake-model-2"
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
    let top_text: String = bridge
        .events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::AssistantTextDelta { delta, .. } if e.scope.is_none() => {
                Some(delta.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(top_text, "V1 done.");
    assert!(bridge.events.iter().any(|e| matches!(
        &e.kind,
        EventKind::TurnFinished {
            outcome: TurnOutcome::Completed
        }
    )));

    // Turn 2: interrupt mid-turn via session/cancel.
    let prior_finishes = bridge
        .events
        .iter()
        .filter(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
        .count();
    bridge.send(Command::prompt_text(CommandId::new("v1-2"), "hold v1"));
    bridge.wait_until("ACP v1 Turn 2 started", |events| {
        events
            .iter()
            .filter(|e| matches!(&e.kind, EventKind::TurnStarted { .. }))
            .count()
            >= 2
    });
    bridge.send(Command::interrupt(CommandId::new("v1-int")));
    bridge.wait_until("ACP v1 Turn 2 interrupted", |events| {
        events
            .iter()
            .filter(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
            .count()
            > prior_finishes
    });
    let last_finish = bridge
        .events
        .iter()
        .rev()
        .find_map(|e| match &e.kind {
            EventKind::TurnFinished { outcome } => Some(outcome.clone()),
            _ => None,
        })
        .expect("ACP v1 TurnFinished outcome");
    assert_eq!(last_finish, TurnOutcome::Interrupted);
    assert_eq!(bridge.finish(), 0);

    // Session 2: resume over ACP v1 (`session/resume`).
    let resume_adapter = AcpAdapter::new(
        dir.path(),
        HeadlessSession::Resume {
            session_id: NativeSessionId::new(session_id),
        },
    )
    .expect("create resumed ACP v1 adapter");
    let resume_req = HeadlessLaunchRequest::resume(dir.path(), NativeSessionId::new(session_id))
        .with_binary("fake-acp");
    let (resume_cli, resume_env) = parse_launch_cli(&resume_adapter, &resume_req);
    let mut resume_bridge = Bridge::start(resume_adapter, resume_cli, scenario, resume_env);
    resume_bridge.wait_until("ACP v1 resumed SessionStarted", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::SessionStarted { .. }))
    });
    resume_bridge.send(Command::prompt_text(
        CommandId::new("v1-resume"),
        "after v1 resume",
    ));
    resume_bridge.wait_until("ACP v1 resume Turn finished", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
    });
    let resumed_text: String = resume_bridge
        .events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::AssistantTextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(resumed_text, "V1 resumed.");
    assert_eq!(resume_bridge.finish(), 0);
}

#[test]
fn acp_v2_adapter_round_trips_config_options_stream_approval_interrupt_and_resume() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_file = dir.path().join("acp-v2-state.json");
    let session_id = "sess-acp-v2";

    let scenario = Scenario {
        session_id: Some(session_id.to_owned()),
        state_file: Some(state_file),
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
                .with_action(Action::Model {
                    model_id: "fake-model-2".to_owned(),
                })
                .with_action(Action::Commands {
                    commands: vec![
                        json!({ "type": "command", "name": "deploy", "description": "Deploy" }),
                    ],
                })
                .with_action(Action::Approval(ApprovalSpec {
                    request_id: Some("perm-v2-1".to_owned()),
                    tool_use_id: "call-v2-1".to_owned(),
                    tool_name: "shell".to_owned(),
                    title: Some("Run ls".to_owned()),
                    decision_reason: Some("Needs shell".to_owned()),
                    input: json!({ "command": "ls" }),
                    permission_suggestions: Vec::new(),
                    suppress_always_allow_rule: false,
                    auto_mode_unchecked: false,
                    options: Vec::new(),
                    timeout_ms: Some(5_000),
                }))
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
                .with_action(Action::WaitForInterrupt {
                    timeout_ms: Some(5_000),
                }),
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
        EventKind::ModelChanged { model, .. } if model == "fake-model-1"
    )));
    assert!(bridge.events.iter().any(
        |e| matches!(&e.kind, EventKind::CommandsChanged { commands } if !commands.is_empty())
    ));

    bridge.send(Command::prompt_text(CommandId::new("v2-1"), "run acp v2"));
    bridge.wait_until("ACP v2 ApprovalRequested", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::ApprovalRequested { .. }))
    });
    let (perm_id, allow_option) = bridge
        .events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ApprovalRequested {
                request_id,
                options,
                title,
                ..
            } => {
                assert_eq!(title, "Run ls");
                let allow = options
                    .iter()
                    .find(|o| o.kind == ApprovalOptionKind::AllowOnce)
                    .expect("AllowOnce option");
                Some((request_id.clone(), allow.id.clone()))
            }
            _ => None,
        })
        .expect("ACP v2 approval event");
    bridge.send(Command::new(
        CommandId::new("v2-approve"),
        CommandBody::AnswerApproval {
            request_id: perm_id,
            option_id: allow_option,
            message: None,
        },
    ));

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
        EventKind::ModelChanged { model, .. } if model == "fake-model-2"
    )));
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
    let top_text: String = bridge
        .events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::AssistantTextDelta { delta, .. } if e.scope.is_none() => {
                Some(delta.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(top_text, "V2 done.");
    let child_text: String = bridge
        .events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::AssistantTextDelta { delta, .. } if e.scope.is_some() => {
                Some(delta.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(child_text, "from v2 child");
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

    // Turn 2: interrupt mid-turn via session/cancel.
    let prior_finishes = bridge
        .events
        .iter()
        .filter(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
        .count();
    bridge.send(Command::prompt_text(CommandId::new("v2-2"), "hold v2"));
    bridge.wait_until("ACP v2 Turn 2 started", |events| {
        events
            .iter()
            .filter(|e| matches!(&e.kind, EventKind::TurnStarted { .. }))
            .count()
            >= 2
    });
    bridge.send(Command::interrupt(CommandId::new("v2-int")));
    bridge.wait_until("ACP v2 Turn 2 interrupted", |events| {
        events
            .iter()
            .filter(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
            .count()
            > prior_finishes
    });
    let last_finish = bridge
        .events
        .iter()
        .rev()
        .find_map(|e| match &e.kind {
            EventKind::TurnFinished { outcome } => Some(outcome.clone()),
            _ => None,
        })
        .expect("ACP v2 TurnFinished outcome");
    assert_eq!(last_finish, TurnOutcome::Interrupted);
    assert_eq!(bridge.finish(), 0);

    // Session 2: resume over ACP v2 (`session/resume`).
    let resume_adapter = AcpAdapter::new(
        dir.path(),
        HeadlessSession::Resume {
            session_id: NativeSessionId::new(session_id),
        },
    )
    .expect("create resumed ACP v2 adapter");
    let resume_req = HeadlessLaunchRequest::resume(dir.path(), NativeSessionId::new(session_id))
        .with_binary("fake-acp");
    let (resume_cli, resume_env) = parse_launch_cli(&resume_adapter, &resume_req);
    let mut resume_bridge = Bridge::start(resume_adapter, resume_cli, scenario, resume_env);
    resume_bridge.wait_until("ACP v2 resumed SessionStarted", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::SessionStarted { .. }))
    });
    resume_bridge.send(Command::prompt_text(
        CommandId::new("v2-resume"),
        "after v2 resume",
    ));
    resume_bridge.wait_until("ACP v2 resume Turn finished", |events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::TurnFinished { .. }))
    });
    let resumed_text: String = resume_bridge
        .events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::AssistantTextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(resumed_text, "V2 resumed.");
    assert_eq!(resume_bridge.finish(), 0);
}
