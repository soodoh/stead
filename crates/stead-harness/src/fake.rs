//! The Harnesses that `stead-fake-harness` is in tests of model options, and their adapter.
//!
//! They speak Claude's wire, and three things that no Harness does:
//!
//! - a `stead_model_options` line has the options that the model offers, as
//!   [`ReportedModelOption`]s;
//! - a `set_model_option` control request sets one of them;
//! - each `--model-option <id>=<value as JSON>` sets one at launch.
//!
//! They are only there with the feature `test-support`, which nothing that is released has.

use std::collections::{BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::adapter::{
    Adapter, AdapterOutput, ClockTick, LaunchSettings, OutputStream, StateBlob, StateError,
};
use crate::capabilities::{Capabilities, Capability, TestedVersionRange};
use crate::catalogue::{Harness, HomeDir, Protocol};
use crate::claude::ClaudeAdapter;
use crate::command::{Command, CommandBody, CommandId};
use crate::event::{Event, EventKind, NativeSessionId, NoticeLevel};
use crate::jsonl::{self, LineBuffer};
use crate::launch::{HeadlessLaunchRequest, LaunchError, LaunchSpec};
use crate::model_option::{
    DeclaredModelOptions, ModelOption, ModelOptionChoice, ReportedModelOption, SPEED_CATEGORY,
};

/// The fake Harnesses, one for each way to have model options.
pub const HARNESSES: &[Harness] = &[
    harness("fake", "Fake"),
    harness("fake-launch", "Fake at launch"),
    harness("fake-unknown", "Fake unknown"),
];

const fn harness(id: &'static str, name: &'static str) -> Harness {
    Harness {
        id,
        name,
        protocol: Protocol::Claude,
        binary: None,
        args: &[],
        env: &[],
        home: Some(HomeDir {
            variable: Some("CLAUDE_CONFIG_DIR"),
            default: ".claude",
        }),
    }
}

/// How a fake Harness has model options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    /// It declares them, and takes a change during a session. This is `fake`.
    Live,
    /// It declares them, and takes them only at launch. This is `fake-launch`.
    AtLaunch,
    /// It takes a change during a session, and only a session says which there are. This is
    /// `fake-unknown`.
    Unknown,
}

impl Kind {
    /// Whether it takes a change during a session.
    fn is_live(self) -> bool {
        self != Self::AtLaunch
    }
}

/// Drives `stead-fake-harness` as one of the [fake Harnesses](HARNESSES).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FakeAdapter {
    kind: Kind,
    claude: ClaudeAdapter,
    lines: LineBuffer,
    /// How many options were set, which numbers the next request.
    requests_sent: u64,
    /// The requests that have no answer yet.
    pending_requests: BTreeSet<String>,
    /// The options that the session last offered.
    offered: Option<Vec<ModelOption>>,
    /// The first option set before the session offered any, whose type nobody knows, and every
    /// command after it.
    waiting: Vec<Command>,
    outputs: VecDeque<AdapterOutput>,
}

impl FakeAdapter {
    /// The adapter for a new process of the fake Harness called `harness`, which opens the session
    /// `session_id`. It is `None` for any other Harness.
    pub fn new(harness: &str, session_id: NativeSessionId) -> Option<Self> {
        let kind = match harness {
            "fake" => Kind::Live,
            "fake-launch" => Kind::AtLaunch,
            "fake-unknown" => Kind::Unknown,
            _ => return None,
        };
        let mut adapter = Self {
            kind,
            claude: ClaudeAdapter::new(session_id),
            lines: LineBuffer::default(),
            requests_sent: 0,
            pending_requests: BTreeSet::new(),
            offered: None,
            waiting: Vec::new(),
            outputs: VecDeque::new(),
        };
        adapter.take_outputs();
        Some(adapter)
    }

    /// Marks this fake Harness process as a native Fork of `parent_session_id`.
    #[must_use]
    pub fn with_fork_origin(mut self, parent_session_id: NativeSessionId) -> Self {
        self.claude = self.claude.with_fork_origin(parent_session_id);
        self
    }

    /// Queues what Claude's adapter has to say, and what this one can do.
    fn take_outputs(&mut self) {
        while let Some(mut output) = self.claude.poll_output() {
            if let AdapterOutput::Event { event } = &mut output {
                // This fake Harness reports its own options through `stead_model_options`.
                if matches!(event.kind, EventKind::ModelOptionsChanged { .. }) {
                    continue;
                }
                if let EventKind::SessionStarted { capabilities, .. } = &mut event.kind {
                    if self.kind.is_live() {
                        capabilities.insert(Capability::SetModelOption);
                    } else {
                        capabilities.remove(Capability::SetModelOption);
                    }
                }
            }
            self.outputs.push_back(output);
        }
    }

    fn handle_line(&mut self, line: &[u8]) {
        let message = jsonl::parse(line).unwrap_or_default();
        if message["type"] == "stead_model_options" {
            let options = Vec::<ReportedModelOption>::deserialize(&message["options"])
                .expect("a scenario has options that can be read");
            self.offered = Some(options.iter().map(|it| it.option.clone()).collect());
            self.emit(EventKind::ModelOptionsChanged { options });
            for command in std::mem::take(&mut self.waiting) {
                self.handle_command(command);
            }
            return;
        }
        let answers = message["response"]["request_id"].as_str();
        if answers.is_some_and(|id| self.pending_requests.remove(id)) {
            if let Some(error) = message["response"]["error"].as_str() {
                let text = format!("The fake Harness refused: {error}");
                let level = NoticeLevel::Error;
                self.emit(EventKind::Notice { level, text });
            }
            return;
        }
        let mut line = line.to_vec();
        line.push(b'\n');
        self.claude.feed_output(OutputStream::Stdout, &line);
        self.take_outputs();
    }

    fn emit(&mut self, kind: EventKind) {
        let event = AdapterOutput::event(Event::new(kind));
        self.outputs.push_back(event);
    }
}

/// What the fake Harnesses can have.
fn options() -> Vec<ModelOption> {
    let option = |id: &str, name: &str, category: Option<&str>, choices: &[&str]| ModelOption {
        id: id.to_owned(),
        name: name.to_owned(),
        description: format!("What {name} does."),
        category: category.map(str::to_owned),
        choices: choices
            .iter()
            .map(|value| ModelOptionChoice {
                value: (*value).to_owned(),
                name: value.to_uppercase(),
            })
            .collect(),
    };
    let speed = Some(SPEED_CATEGORY);
    vec![
        option("fast", "Fast mode", speed, &[]),
        option("tier", "Tier", speed, &["standard", "quick"]),
        option("deep", "Deep work", None, &[]),
        option("style", "Style", Some("model_config"), &["plain", "true"]),
    ]
}

impl Adapter for FakeAdapter {
    const ID: &'static str = "fake";
    const STATE_VERSION: u32 = 1;

    fn static_capabilities(&self) -> Capabilities {
        let mut capabilities = self.claude.static_capabilities();
        if self.kind.is_live() {
            capabilities.insert(Capability::SetModelOption);
        } else {
            capabilities.remove(Capability::SetModelOption);
        }
        capabilities
    }

    fn launch_settings(&self) -> LaunchSettings {
        LaunchSettings {
            model_options: !self.kind.is_live(),
            ..self.claude.launch_settings()
        }
    }

    fn model_options(&self) -> DeclaredModelOptions {
        match self.kind {
            Kind::Live | Kind::AtLaunch => DeclaredModelOptions::Known(options()),
            Kind::Unknown => DeclaredModelOptions::Unknown,
        }
    }

    fn tested_versions(&self) -> TestedVersionRange {
        self.claude.tested_versions()
    }

    fn headless_launch_spec(
        &self,
        request: &HeadlessLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        request.check_settings(self.launch_settings())?;
        let mut request = request.clone();
        let model_options = std::mem::take(&mut request.model_options);
        let mut spec = self.claude.headless_launch_spec(&request)?;
        for (id, value) in model_options {
            let value = json!(value);
            let set = ["--model-option".to_owned(), format!("{id}={value}")];
            spec.args.extend(set);
        }
        Ok(spec)
    }

    fn open_requests(&self) -> Vec<Event> {
        self.claude.open_requests()
    }

    fn feed_output(&mut self, stream: OutputStream, bytes: &[u8]) {
        if stream == OutputStream::Stdout {
            for line in self.lines.push(bytes) {
                self.handle_line(&line);
            }
        }
    }

    fn handle_command(&mut self, command: Command) {
        let sets_unknown = self.kind == Kind::Unknown
            && self.offered.is_none()
            && matches!(command.body, CommandBody::SetModelOption { .. });
        if sets_unknown || !self.waiting.is_empty() {
            self.waiting.push(command);
            return;
        }
        let CommandBody::SetModelOption { option, value } = command.body else {
            self.claude.handle_command(command);
            self.take_outputs();
            return;
        };
        let mut offered = self.offered.iter().flatten();
        let known = offered.find(|offered| offered.id == option);
        let value = known
            .and_then(|known| known.accept(&value))
            .unwrap_or(value);
        self.requests_sent += 1;
        let request_id = format!("stead-option-{}", self.requests_sent);
        let request: Value = json!({
            "type": "control_request",
            "request_id": request_id,
            "request": {"subtype": "set_model_option", "option": option, "value": value},
        });
        self.pending_requests.insert(request_id);
        let bytes = format!("{request}\n");
        let write = AdapterOutput::write_for_command(command.id, bytes);
        self.outputs.push_back(write);
    }

    fn held_commands(&self) -> Vec<CommandId> {
        let waiting = self.waiting.iter().map(|command| command.id.clone());
        self.claude
            .held_commands()
            .into_iter()
            .chain(waiting)
            .collect()
    }

    fn has_saved_session(&self) -> bool {
        self.claude.has_saved_session()
    }

    fn exit_requested(&self) -> bool {
        self.claude.exit_requested()
    }

    fn tick(&mut self, now: ClockTick) {
        self.claude.tick(now);
        self.take_outputs();
    }

    fn next_tick(&self) -> Option<ClockTick> {
        self.claude.next_tick()
    }

    fn finish_output(&mut self, stream: OutputStream) {
        let unfinished = self.lines.take();
        if stream == OutputStream::Stdout && !unfinished.is_empty() {
            self.handle_line(&unfinished);
        }
        self.claude.finish_output(stream);
        self.take_outputs();
    }

    fn poll_output(&mut self) -> Option<AdapterOutput> {
        self.outputs.pop_front()
    }

    fn save_state(&self) -> Result<StateBlob, StateError> {
        StateBlob::encode(Self::ID, Self::STATE_VERSION, self)
    }

    fn restore_state(blob: &StateBlob) -> Result<Self, StateError> {
        blob.decode(Self::ID, Self::STATE_VERSION)
    }
}
