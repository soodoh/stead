//! Shared line-oriented fake [`Adapter`] used across the adapter and driver test suites.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};
use serde_json::json;
use stead_harness::adapter::{
    Adapter, AdapterOutput, ClockTick, ExitRequest, OutputStream, StateBlob, StateError,
};
use stead_harness::capabilities::{Capabilities, Capability, HarnessVersion, TestedVersionRange};
use stead_harness::command::{Command, CommandBody, ContentBlock};
use stead_harness::event::{Event, EventKind, MessageId, NativeSessionId, TurnCause, TurnOutcome};
use stead_harness::launch::{HeadlessLaunchRequest, HeadlessSession, LaunchError, LaunchSpec};
use stead_harness::request::{AnswerError, Question, QuestionAnswer, QuestionId, RequestId};

/// Line-delimited fake adapter exercising the public [`Adapter`] trait end to end.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestLineAdapter {
    partial_line: String,
    active_turn: bool,
    deadline: Option<ClockTick>,
    pending: VecDeque<AdapterOutput>,
    open_requests: Vec<Event>,
}

impl TestLineAdapter {
    /// Creates an adapter with no queued startup output.
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self {
            partial_line: String::new(),
            active_turn: false,
            deadline: None,
            pending: VecDeque::new(),
            open_requests: Vec::new(),
        }
    }

    /// Creates an adapter that immediately queues a protocol-internal `INIT\n` handshake.
    #[allow(dead_code)]
    pub fn with_handshake() -> Self {
        let mut adapter = Self::new();
        adapter
            .pending
            .push_back(AdapterOutput::write_protocol(b"INIT\n"));
        adapter
    }

    fn process_line(&mut self, line: &str) {
        if let Some(id) = line.strip_prefix("STARTED:") {
            self.pending.push_back(AdapterOutput::event(Event::new(
                EventKind::SessionStarted {
                    session_id: NativeSessionId::new(id),
                    harness_version: Some("1.0.0".to_owned()),
                    capabilities: self.static_capabilities(),
                },
            )));
        } else if let Some(text) = line.strip_prefix("DELTA:") {
            if !self.active_turn {
                self.active_turn = true;
                self.pending
                    .push_back(AdapterOutput::event(Event::new(EventKind::TurnStarted {
                        cause: TurnCause::Message,
                    })));
            }
            self.pending.push_back(AdapterOutput::event(Event::new(
                EventKind::AssistantTextDelta {
                    message_id: MessageId::new("msg-1"),
                    delta: text.to_owned(),
                },
            )));
        } else if let Some(id) = line.strip_prefix("ASK_NUMBER:") {
            let asked = Event::new(EventKind::QuestionAsked {
                request_id: RequestId::new(id),
                call_id: None,
                questions: vec![Question {
                    id: QuestionId::new("count"),
                    header: None,
                    text: "How many?".to_owned(),
                    options: Vec::new(),
                    multi_select: false,
                    free_text: true,
                    required: true,
                    default: None,
                    min_selected: None,
                    max_selected: None,
                }],
                blocking: true,
            });
            self.open_requests.push(asked.clone());
            self.pending.push_back(AdapterOutput::event(asked));
        } else if line == "END" {
            self.active_turn = false;
            self.deadline = None;
            self.pending
                .push_back(AdapterOutput::event(Event::new(EventKind::TurnFinished {
                    outcome: TurnOutcome::Completed,
                })));
        } else if !line.is_empty() {
            self.pending
                .push_back(AdapterOutput::event(Event::new(EventKind::Unrecognized {
                    wire_type: None,
                    raw: json!(line),
                })));
        }
    }
}

impl Adapter for TestLineAdapter {
    const ID: &'static str = "test-line-adapter";
    const STATE_VERSION: u32 = 1;

    fn static_capabilities(&self) -> Capabilities {
        Capabilities::from_iter([Capability::Streaming, Capability::Interrupt])
    }

    fn tested_versions(&self) -> TestedVersionRange {
        TestedVersionRange::bounded(HarnessVersion::new(1, 0, 0), HarnessVersion::new(1, 9, 0))
            .expect("valid version range")
    }

    fn headless_launch_spec(
        &self,
        request: &HeadlessLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        let mut spec = LaunchSpec::new(
            request
                .profile
                .binary
                .clone()
                .unwrap_or_else(|| "test-line".into()),
            request.cwd.clone(),
        );
        match &request.session {
            HeadlessSession::New { session_id } => {
                if let Some(id) = session_id {
                    spec.args.push(format!("--session-id={id}"));
                }
            }
            HeadlessSession::Resume { session_id } => {
                spec.args.push(format!("--resume={session_id}"));
            }
            HeadlessSession::Fork { .. } => {
                return Err(LaunchError::Unsupported("Fork".to_owned()));
            }
        }
        spec.env = request.profile.env.clone();
        Ok(spec)
    }

    fn open_requests(&self) -> Vec<Event> {
        self.open_requests.clone()
    }

    fn check_own_rules(
        &self,
        _request_id: &RequestId,
        answers: &[QuestionAnswer],
    ) -> Result<(), AnswerError> {
        for QuestionAnswer {
            question_id, text, ..
        } in answers
        {
            if let Some(text) = text
                && text.parse::<f64>().is_err()
            {
                return Err(AnswerError::Refused {
                    question_id: question_id.clone(),
                    reason: "it isn't a number".to_owned(),
                });
            }
        }
        Ok(())
    }

    fn feed_output(&mut self, stream: OutputStream, bytes: &[u8]) {
        if stream != OutputStream::Stdout {
            return;
        }
        self.partial_line.push_str(&String::from_utf8_lossy(bytes));
        while let Some(newline) = self.partial_line.find('\n') {
            let line: String = self.partial_line.drain(..=newline).collect();
            self.process_line(line.trim_end_matches(['\r', '\n']));
        }
    }

    fn handle_command(&mut self, command: Command) {
        match command.body {
            CommandBody::Prompt { content } => {
                let mut payload = String::from("SAY:");
                for block in content {
                    if let ContentBlock::Text { text } = block {
                        payload.push_str(&text);
                    }
                }
                payload.push('\n');
                self.pending
                    .push_back(AdapterOutput::write_for_command(command.id, payload));
            }
            CommandBody::Interrupt => {
                self.deadline = Some(ClockTick::from_unix_millis(10_000));
                self.pending
                    .push_back(AdapterOutput::write_for_command(command.id, b"STOP\n"));
            }
            _ => {}
        }
    }

    fn tick(&mut self, now: ClockTick) {
        if let Some(deadline) = self.deadline
            && now >= deadline
        {
            self.deadline = None;
            self.pending
                .push_back(AdapterOutput::RequestExit(ExitRequest {
                    reason: "interrupt timeout".to_owned(),
                    force: true,
                }));
        }
    }

    fn next_tick(&self) -> Option<ClockTick> {
        self.deadline
    }

    fn finish_output(&mut self, stream: OutputStream) {
        if stream == OutputStream::Stdout && self.active_turn {
            self.active_turn = false;
            self.pending
                .push_back(AdapterOutput::event(Event::new(EventKind::TurnFinished {
                    outcome: TurnOutcome::Interrupted,
                })));
        }
    }

    fn poll_output(&mut self) -> Option<AdapterOutput> {
        self.pending.pop_front()
    }

    fn save_state(&self) -> Result<StateBlob, StateError> {
        StateBlob::encode(Self::ID, Self::STATE_VERSION, self)
    }

    fn restore_state(blob: &StateBlob) -> Result<Self, StateError> {
        blob.decode(Self::ID, Self::STATE_VERSION)
    }
}
