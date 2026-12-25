//! The adapter of whichever Harness a process runs.

use std::io;
use std::path::Path;

use stead_harness::catalogue::Protocol;
use stead_harness::launch::{HeadlessLaunchRequest, HeadlessSession};
use stead_harness::{
    AcpAdapter, Adapter, AdapterOutput, Capabilities, ClaudeAdapter, ClockTick, Command, CommandId,
    LaunchError, LaunchSettings, LaunchSpec, NativeSessionId, OutputStream, PiAdapter, StateBlob,
    StateError, TestedVersionRange,
};
use stead_protocol::thread::AccessLevel;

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
}

/// Runs `$body` with the adapter that `$self` is.
macro_rules! with {
    ($self:expr, $adapter:ident => $body:expr) => {
        match $self {
            HarnessAdapter::Claude($adapter) => $body,
            HarnessAdapter::Pi($adapter) => $body,
            HarnessAdapter::Acp($adapter) => $body,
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

/// What an adapter for this protocol supports, whatever the session, and what it can set when it
/// launches.
pub fn supported(protocol: Protocol) -> (Capabilities, LaunchSettings) {
    let session = HeadlessSession::New { session_id: None };
    let adapter = HarnessAdapter::new(
        protocol,
        Path::new("/"),
        &session,
        stead_harness::AccessLevel::FullAccess,
    );
    let adapter = adapter.expect("every adapter can start a session in the root directory");
    with!(&adapter, it => (it.static_capabilities(), it.launch_settings()))
}

impl HarnessAdapter {
    /// The adapter for a new process, which opens `session` in `cwd`. The access level is the one
    /// it will be launched with.
    pub fn new(
        protocol: Protocol,
        cwd: &Path,
        session: &HeadlessSession,
        access_level: stead_harness::AccessLevel,
    ) -> Result<Self, LaunchError> {
        Ok(match protocol {
            Protocol::Claude => {
                let id = session.session_id().cloned();
                let id = id.unwrap_or_else(|| NativeSessionId::new(""));
                Self::Claude(Box::new(ClaudeAdapter::new(id)))
            }
            Protocol::Pi => Self::Pi(Box::new(PiAdapter::new(session.clone()))),
            Protocol::Acp => {
                let adapter = AcpAdapter::new(cwd, session.clone())?;
                Self::Acp(Box::new(adapter.with_access_level(access_level)))
            }
            protocol => {
                let problem = format!("no adapter for {protocol:?}");
                return Err(LaunchError::Unsupported(problem));
            }
        })
    }

    /// The adapter that a saved state is of.
    pub fn restore(state: &StateBlob) -> Result<Self, StateError> {
        Ok(match state.adapter_id.as_str() {
            PiAdapter::ID => Self::Pi(Box::new(PiAdapter::restore_state(state)?)),
            AcpAdapter::ID => Self::Acp(Box::new(AcpAdapter::restore_state(state)?)),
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

    /// [`Adapter::held_commands`].
    pub fn held_commands(&self) -> Vec<CommandId> {
        with!(self, adapter => adapter.held_commands())
    }

    /// [`Adapter::has_saved_session`].
    pub fn has_saved_session(&self) -> bool {
        with!(self, adapter => adapter.has_saved_session())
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
}
