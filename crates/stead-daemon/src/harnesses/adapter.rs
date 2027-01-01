//! The adapter of whichever Harness a process runs.

use std::io;
use std::path::Path;

use stead_harness::agy::{AgyAdapter, AgyReader};
use stead_harness::catalogue::{Harness, Protocol};
#[cfg(feature = "test-support")]
use stead_harness::fake::FakeAdapter;
use stead_harness::launch::{
    HeadlessLaunchRequest, HeadlessSession, LaunchProfile, OneShotLaunchRequest, ProbeKind,
    ProbeLaunchRequest, ProbeReport, SignInLaunchRequest,
};
use stead_harness::reader::ReaderError;
use stead_harness::request::{AnswerError, QuestionAnswer, RequestId};
use stead_harness::{
    AcpAdapter, Adapter, AdapterOutput, Anchor, AnchorKind, Attachment, BackgroundWorkId,
    Capabilities, ClaudeAdapter, ClockTick, Command, CommandId, DeclaredModelOptions, Event,
    LaunchError, LaunchSettings, LaunchSpec, McpServerSpec, NativeSessionId, OutputError,
    OutputStream, PiAdapter, StateBlob, StateError, SubagentScope, TestedVersionRange,
};
use stead_holder::paths::HolderId;
use stead_protocol::thread::AccessLevel;

use crate::database::harness_sessions::HarnessSession;
use crate::random;

/// One adapter of any kind. [`Adapter`] itself can't be used as a trait object.
#[derive(Debug)]
pub enum HarnessAdapter {
    /// Claude Code's.
    Claude(Box<ClaudeAdapter>),
    /// pi's.
    Pi(Box<PiAdapter>),
    /// That of an agent that speaks ACP.
    Acp(Box<AcpAdapter>),
    /// Antigravity's (`agy acp`), layered on ACP v1 and `AgyReader`.
    Agy(Box<AgyAdapter>),
    /// That of a fake Harness with model options.
    #[cfg(feature = "test-support")]
    Fake(Box<FakeAdapter>),
}

/// Runs `$body` with the adapter that `$self` is.
macro_rules! with {
    ($self:expr, $adapter:ident => $body:expr) => {
        match $self {
            HarnessAdapter::Claude($adapter) => $body,
            HarnessAdapter::Pi($adapter) => $body,
            HarnessAdapter::Acp($adapter) => $body,
            HarnessAdapter::Agy($adapter) => $body,
            #[cfg(feature = "test-support")]
            HarnessAdapter::Fake($adapter) => $body,
        }
    };
}

/// The adapters' form of an access level.
pub fn access_level(level: AccessLevel) -> stead_harness::AccessLevel {
    match level {
        AccessLevel::Supervised => stead_harness::AccessLevel::Supervised,
        AccessLevel::AutoAcceptEdits => stead_harness::AccessLevel::AutoAcceptEdits,
        AccessLevel::Auto => stead_harness::AccessLevel::Auto,
        AccessLevel::FullAccess => stead_harness::AccessLevel::FullAccess,
    }
}

/// The wire's form of an access level, such as the one in the settings.
pub fn wire_access_level(level: stead_harness::AccessLevel) -> AccessLevel {
    match level {
        stead_harness::AccessLevel::Supervised => AccessLevel::Supervised,
        stead_harness::AccessLevel::AutoAcceptEdits => AccessLevel::AutoAcceptEdits,
        stead_harness::AccessLevel::Auto => AccessLevel::Auto,
        stead_harness::AccessLevel::FullAccess => AccessLevel::FullAccess,
    }
}

/// A new Harness session, with an id where the Harness takes one.
pub fn new_session(protocol: Protocol) -> io::Result<HeadlessSession> {
    let session_id = match protocol {
        Protocol::Claude | Protocol::Pi => Some(NativeSessionId::new(random::uuid()?.to_string())),
        // An ACP agent chooses it.
        _ => None,
    };
    Ok(HeadlessSession::New { session_id })
}

/// A forked Harness session, with a fresh id where the Harness takes one.
pub fn fork_session(
    protocol: Protocol,
    parent_session_id: NativeSessionId,
    at: Option<Anchor>,
) -> io::Result<HeadlessSession> {
    let session_id = match protocol {
        Protocol::Claude | Protocol::Pi => Some(NativeSessionId::new(random::uuid()?.to_string())),
        // An ACP agent chooses it.
        _ => None,
    };
    Ok(HeadlessSession::Fork {
        parent_session_id,
        at,
        session_id,
    })
}

/// What an adapter for this Harness supports, whatever the session, and what it can set when it
/// launches.
pub fn supported(harness: &Harness) -> (Capabilities, LaunchSettings) {
    let adapter = HarnessAdapter::without_session(harness);
    (adapter.static_capabilities(), adapter.launch_settings())
}

/// What an adapter for this Harness can say about its model options without a session.
pub fn declared_model_options(harness: &Harness) -> DeclaredModelOptions {
    let adapter = HarnessAdapter::without_session(harness);
    with!(&adapter, adapter => adapter.model_options())
}

/// What the process that runs `session` can do: as its Harness said, if it has, and otherwise what
/// its adapter supports whatever the session.
pub fn capabilities(session: &HarnessSession) -> Capabilities {
    let static_capabilities = || {
        let process = session.process.as_ref()?;
        let adapter = HarnessAdapter::restore(&process.adapter_state).ok()?;
        Some(adapter.static_capabilities())
    };
    let live = session.capabilities.clone();
    live.or_else(static_capabilities).unwrap_or_default()
}

/// The versions of this Harness that Stead was tested with.
pub fn tested_versions(harness: &Harness) -> TestedVersionRange {
    HarnessAdapter::without_session(harness).tested_versions()
}

/// Whether this Harness has a TUI that Stead can start to sign in.
pub fn signs_in(harness: &Harness) -> bool {
    let request = SignInLaunchRequest {
        cwd: "/".into(),
        profile: LaunchProfile::default(),
    };
    let spec = HarnessAdapter::without_session(harness).sign_in_launch_spec(&request);
    !matches!(spec, Err(LaunchError::Unsupported(_)))
}

impl HarnessAdapter {
    /// An adapter for what has nothing to do with any session, such as asking for the version.
    pub fn without_session(harness: &Harness) -> Self {
        let session = HeadlessSession::New { session_id: None };
        Self::new(harness, Path::new("/"), &session)
            .expect("every adapter can start a session in the root directory")
    }

    /// The adapter for a new process, which opens `session` in `cwd`.
    pub fn new(
        harness: &Harness,
        cwd: &Path,
        session: &HeadlessSession,
    ) -> Result<Self, LaunchError> {
        #[cfg(feature = "test-support")]
        {
            let id = session.session_id().cloned();
            let id = id.unwrap_or_else(|| NativeSessionId::new(""));
            if let Some(mut adapter) = FakeAdapter::new(harness.id, id) {
                if let HeadlessSession::Fork {
                    parent_session_id, ..
                } = session
                {
                    adapter = adapter.with_fork_origin(parent_session_id.clone());
                }
                return Ok(Self::Fake(Box::new(adapter)));
            }
        }
        Ok(match (harness.id, harness.protocol) {
            ("agy", _) => Self::Agy(Box::new(AgyAdapter::new(cwd, session.clone())?)),
            (_, Protocol::Claude) => {
                let id = session.session_id().cloned();
                let id = id.unwrap_or_else(|| NativeSessionId::new(""));
                let mut adapter = ClaudeAdapter::new(id);
                if let HeadlessSession::Fork {
                    parent_session_id, ..
                } = session
                {
                    adapter = adapter.with_fork_origin(parent_session_id.clone());
                }
                Self::Claude(Box::new(adapter))
            }
            (_, Protocol::Pi) => Self::Pi(Box::new(PiAdapter::new(session.clone()))),
            (_, Protocol::Acp) => Self::Acp(Box::new(AcpAdapter::new(cwd, session.clone())?)),
            (_, protocol) => {
                let problem = format!("no adapter for {protocol:?}");
                return Err(LaunchError::Unsupported(problem));
            }
        })
    }

    /// Tells the adapter which process it drives, and the access level that is launched with.
    /// Only ACP needs either: it has no launch setting for access, and no ids of its own that
    /// tell the processes of a session apart.
    #[must_use]
    pub fn for_process(self, id: &HolderId, access_level: stead_harness::AccessLevel) -> Self {
        match self {
            Self::Acp(adapter) => {
                let adapter = adapter.with_process_id(id.as_str());
                Self::Acp(Box::new(adapter.with_access_level(access_level)))
            }
            Self::Agy(adapter) => {
                let adapter = adapter.with_process_id(id.as_str());
                Self::Agy(Box::new(adapter.with_access_level(access_level)))
            }
            other => other,
        }
    }

    /// Whether this adapter supports injecting Stead's stdio MCP server.
    pub fn supports_mcp_injection(&self) -> bool {
        match self {
            #[cfg(feature = "test-support")]
            Self::Fake(_) => false,
            _ => true,
        }
    }

    /// Configures Stead's injected MCP server on this adapter (for ACP `mcpServers` + pre-approval
    /// and Claude/pi rejection detection).
    #[must_use]
    pub fn with_mcp_server(self, mcp_server: McpServerSpec) -> Self {
        match self {
            Self::Claude(adapter) => {
                Self::Claude(Box::new(adapter.with_mcp_server(mcp_server.name)))
            }
            Self::Pi(adapter) => Self::Pi(Box::new(adapter.with_mcp_server(mcp_server.name))),
            Self::Acp(adapter) => Self::Acp(Box::new(adapter.with_mcp_server(mcp_server))),
            Self::Agy(adapter) => Self::Agy(Box::new(adapter.with_mcp_server(mcp_server))),
            #[cfg(feature = "test-support")]
            Self::Fake(adapter) => Self::Fake(adapter),
        }
    }

    /// Configures Stead's fixed instructions text on ACP/agy adapters (Claude and pi read
    /// `HeadlessLaunchRequest::instructions`).
    #[must_use]
    pub fn with_instructions(self, instructions: impl Into<String>) -> Self {
        match self {
            Self::Acp(adapter) => Self::Acp(Box::new(adapter.with_instructions(instructions))),
            Self::Agy(adapter) => Self::Agy(Box::new(adapter.with_instructions(instructions))),
            other => other,
        }
    }

    /// Seeds prompt-borne instructions already delivered in an earlier process of an ACP/agy
    /// session that lacks native `Capability::SystemPrompt`.
    #[must_use]
    pub fn with_prompt_instructions_delivered(
        self,
        fingerprint: impl Into<String>,
        anchor: Option<Anchor>,
    ) -> Self {
        let message_id = anchor
            .and_then(|anchor| (anchor.kind == AnchorKind::AcpMessageId).then_some(anchor.value));
        match self {
            Self::Acp(adapter) => Self::Acp(Box::new(
                adapter.with_prompt_instructions_delivered(fingerprint, message_id),
            )),
            Self::Agy(adapter) => Self::Agy(Box::new(
                adapter.with_prompt_instructions_delivered(fingerprint, message_id),
            )),
            other => other,
        }
    }

    /// Passes `--system-prompt-snapshot off` on a resumed or forked Claude launch so Claude uses
    /// this launch's `--append-system-prompt` instead of the session's recorded snapshot.
    #[must_use]
    pub fn without_system_prompt_snapshot(self) -> Self {
        match self {
            Self::Claude(adapter) => {
                Self::Claude(Box::new(adapter.without_system_prompt_snapshot()))
            }
            other => other,
        }
    }

    /// Whether this adapter drives Antigravity and needs child-work polling through [`AgyReader`].
    pub fn is_agy(&self) -> bool {
        matches!(self, Self::Agy(_))
    }

    /// The active native session id of an Antigravity adapter, once known.
    pub fn agy_session_id(&self) -> Option<&NativeSessionId> {
        match self {
            Self::Agy(adapter) => adapter.session_id(),
            _ => None,
        }
    }

    /// Whether this adapter is an Antigravity adapter with Subagents to poll, or with one that live
    /// output started and the transcript has yet to name.
    pub fn has_agy_child_work(&self) -> bool {
        match self {
            Self::Agy(adapter) => adapter.has_child_work(),
            _ => false,
        }
    }

    /// Polls [`AgyReader`] for new Subagent-scoped child-work events on an Antigravity adapter.
    pub fn poll_child_work(&mut self, reader: &AgyReader) -> Result<Vec<Event>, ReaderError> {
        match self {
            Self::Agy(adapter) => adapter.poll_child_work(reader),
            _ => Ok(Vec::new()),
        }
    }

    /// The last poll of an Antigravity adapter's child work, after its process exited and all its
    /// output was fed.
    pub fn finish_child_work(&mut self, reader: &AgyReader) -> Result<Vec<Event>, ReaderError> {
        match self {
            Self::Agy(adapter) => adapter.finish_child_work(reader),
            _ => Ok(Vec::new()),
        }
    }

    /// Seeds persisted per-conversation step anchors, known Subagent ids, and nested parent links
    /// on a resumed Antigravity adapter.
    #[must_use]
    pub fn with_agy_cursors(
        self,
        parent_cursor: Option<Anchor>,
        subagent_cursors: std::collections::BTreeMap<NativeSessionId, Anchor>,
        known_subagents: impl IntoIterator<Item = NativeSessionId>,
        subagent_parents: impl IntoIterator<Item = (NativeSessionId, NativeSessionId)>,
    ) -> Self {
        match self {
            Self::Agy(adapter) => Self::Agy(Box::new(
                adapter
                    .with_cursors(parent_cursor, subagent_cursors)
                    .with_tracked_subagents(known_subagents)
                    .with_subagent_parents(subagent_parents),
            )),
            other => other,
        }
    }

    /// Arms a pending Claude Rewind cut so the resumed launch passes `--resume-session-at`.
    #[must_use]
    pub fn with_pending_rewind(self, anchor: Anchor) -> Self {
        match self {
            Self::Claude(adapter) => Self::Claude(Box::new(adapter.with_pending_rewind(anchor))),
            other => other,
        }
    }

    /// The pending Claude Rewind cut held by this adapter, if any.
    pub fn pending_rewind(&self) -> Option<&Anchor> {
        match self {
            Self::Claude(adapter) => adapter.pending_rewind(),
            _ => None,
        }
    }

    /// Whether this live ACP process currently knows a rewind cursor immediately after `anchor`.
    pub fn can_rewind_to(&self, anchor: &Anchor) -> bool {
        match self {
            Self::Acp(adapter) => adapter.can_rewind_to(anchor),
            _ => false,
        }
    }

    /// Whether this live ACP process currently knows a fork cursor immediately after `anchor`.
    pub fn can_fork_at(&self, anchor: &Anchor) -> bool {
        match self {
            Self::Acp(adapter) => adapter.can_fork_at(anchor),
            _ => false,
        }
    }

    /// Advances an Antigravity adapter's parent transcript cursor after a native Fork opens.
    pub fn advance_agy_parent_cursor(&mut self, cursor: Anchor) {
        if let Self::Agy(adapter) = self {
            adapter.advance_parent_cursor(cursor);
        }
    }

    /// The adapter that a saved state is of.
    pub fn restore(state: &StateBlob) -> Result<Self, StateError> {
        Ok(match state.adapter_id.as_str() {
            PiAdapter::ID => Self::Pi(Box::new(PiAdapter::restore_state(state)?)),
            AcpAdapter::ID => Self::Acp(Box::new(AcpAdapter::restore_state(state)?)),
            AgyAdapter::ID => Self::Agy(Box::new(AgyAdapter::restore_state(state)?)),
            #[cfg(feature = "test-support")]
            FakeAdapter::ID => Self::Fake(Box::new(FakeAdapter::restore_state(state)?)),
            // It refuses the state of any other.
            _ => Self::Claude(Box::new(ClaudeAdapter::restore_state(state)?)),
        })
    }

    /// [`Adapter::static_capabilities`].
    pub fn static_capabilities(&self) -> Capabilities {
        with!(self, adapter => adapter.static_capabilities())
    }

    /// [`Adapter::launch_settings`].
    pub fn launch_settings(&self) -> LaunchSettings {
        with!(self, adapter => adapter.launch_settings())
    }

    /// [`Adapter::tested_versions`].
    pub fn tested_versions(&self) -> TestedVersionRange {
        with!(self, adapter => adapter.tested_versions())
    }

    /// [`Adapter::headless_launch_spec`].
    pub fn headless_launch_spec(
        &self,
        request: &HeadlessLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        with!(self, adapter => adapter.headless_launch_spec(request))
    }

    /// [`Adapter::sign_in_launch_spec`].
    pub fn sign_in_launch_spec(
        &self,
        request: &SignInLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        with!(self, adapter => adapter.sign_in_launch_spec(request))
    }

    /// [`Adapter::one_shot_launch_spec`].
    pub fn one_shot_launch_spec(
        &self,
        request: &OneShotLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        with!(self, adapter => adapter.one_shot_launch_spec(request))
    }

    /// [`Adapter::parse_one_shot`].
    pub fn parse_one_shot(&self, stdout: &[u8]) -> Result<String, OutputError> {
        with!(self, adapter => adapter.parse_one_shot(stdout))
    }

    /// Whether this Harness supports [`ProbeKind::Models`] (asking for models without opening a
    /// session). Generic ACP agents return `false` and supply models only from live sessions.
    pub fn supports_models_probe(harness: &Harness) -> bool {
        let request = ProbeLaunchRequest {
            cwd: "/".into(),
            probe: ProbeKind::Models,
            profile: LaunchProfile::default(),
        };
        let spec = Self::without_session(harness).probe_launch_spec(&request);
        !matches!(spec, Err(LaunchError::Unsupported(_)))
    }

    /// [`Adapter::probe_launch_spec`].
    pub fn probe_launch_spec(
        &self,
        request: &ProbeLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        with!(self, adapter => adapter.probe_launch_spec(request))
    }

    /// [`Adapter::probe_stdin`].
    pub fn probe_stdin(&self, probe: ProbeKind) -> Vec<u8> {
        with!(self, adapter => adapter.probe_stdin(probe))
    }

    /// [`Adapter::parse_probe`].
    pub fn parse_probe(&self, probe: ProbeKind, stdout: &[u8]) -> Result<ProbeReport, OutputError> {
        with!(self, adapter => adapter.parse_probe(probe, stdout))
    }

    /// [`Adapter::feed_output`].
    pub fn feed_output(&mut self, stream: OutputStream, bytes: &[u8]) {
        with!(self, adapter => adapter.feed_output(stream, bytes));
    }

    /// [`Adapter::finish_output`].
    pub fn finish_output(&mut self, stream: OutputStream) {
        with!(self, adapter => adapter.finish_output(stream));
    }

    /// [`Adapter::handle_command`].
    pub fn handle_command(&mut self, command: Command) {
        with!(self, adapter => adapter.handle_command(command));
    }

    /// [`Adapter::native_attachment`].
    pub fn native_attachment(&self, media_type: &str, contents: &[u8]) -> Option<Attachment> {
        with!(self, adapter => adapter.native_attachment(media_type, contents))
    }

    /// [`Adapter::knows_native_attachments`].
    pub fn knows_native_attachments(&self) -> bool {
        with!(self, adapter => adapter.knows_native_attachments())
    }

    /// [`Adapter::held_commands`].
    pub fn held_commands(&self) -> Vec<CommandId> {
        with!(self, adapter => adapter.held_commands())
    }

    /// [`Adapter::has_saved_session`].
    pub fn has_saved_session(&self) -> bool {
        with!(self, adapter => adapter.has_saved_session())
    }

    /// [`Adapter::exit_requested`].
    pub fn exit_requested(&self) -> bool {
        with!(self, adapter => adapter.exit_requested())
    }

    /// [`Adapter::tick`].
    pub fn tick(&mut self, now: ClockTick) {
        with!(self, adapter => adapter.tick(now));
    }

    /// [`Adapter::next_tick`].
    pub fn next_tick(&self) -> Option<ClockTick> {
        with!(self, adapter => adapter.next_tick())
    }

    /// [`Adapter::poll_output`].
    pub fn poll_output(&mut self) -> Option<AdapterOutput> {
        with!(self, adapter => adapter.poll_output())
    }

    /// [`Adapter::save_state`].
    pub fn save_state(&self) -> Result<StateBlob, StateError> {
        with!(self, adapter => adapter.save_state())
    }

    /// [`Adapter::open_requests`].
    pub fn open_requests(&self) -> Vec<Event> {
        with!(self, adapter => adapter.open_requests())
    }

    /// [`Adapter::work_of_subagent`].
    pub fn work_of_subagent(&self, subagent: &SubagentScope) -> BackgroundWorkId {
        with!(self, adapter => adapter.work_of_subagent(subagent))
    }

    /// [`Adapter::check_answers`].
    pub fn check_answers(
        &self,
        request_id: &RequestId,
        answers: &[QuestionAnswer],
    ) -> Result<(), AnswerError> {
        with!(self, adapter => adapter.check_answers(request_id, answers))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use stead_harness::EventKind;

    use super::*;

    /// The id of what an agent asks in a resumed session, before Steady sent anything.
    fn first_request(holder_id: &str) -> String {
        let session = HeadlessSession::Resume {
            session_id: NativeSessionId::new("s"),
        };
        let acp = stead_harness::catalogue::harness("acp").unwrap();
        let adapter = HarnessAdapter::new(acp, Path::new("/"), &session).unwrap();
        let holder_id = HolderId::new(holder_id).unwrap();
        let level = stead_harness::AccessLevel::FullAccess;
        let mut adapter = adapter.for_process(&holder_id, level);
        let options = json!([{"optionId": "yes", "name": "Yes", "kind": "allow_once"}]);
        for line in [
            json!({"jsonrpc": "2.0", "id": 0, "result": {"protocolVersion": 2,
                "info": {"name": "a", "version": "1"}, "capabilities": {"session": {}}}}),
            json!({"jsonrpc": "2.0", "id": 1, "result": {}}),
            json!({"jsonrpc": "2.0", "id": 1, "method": "session/request_permission",
                "params": {"sessionId": "s", "title": "Go on?", "options": options}}),
        ] {
            adapter.feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
        }
        let outputs = std::iter::from_fn(|| adapter.poll_output());
        let mut ids = outputs.filter_map(|output| match output {
            AdapterOutput::Event { event } => match event.kind {
                EventKind::ApprovalRequested { request_id, .. } => Some(request_id.to_string()),
                _ => None,
            },
            _ => None,
        });
        ids.next().expect("the agent asked")
    }

    #[test]
    fn processes_of_one_session_ask_with_different_ids() {
        let first = first_request("01JFQ0000000000000000000AB");
        assert_ne!(first, first_request("01JFQ0000000000000000000AC"));
    }
}
