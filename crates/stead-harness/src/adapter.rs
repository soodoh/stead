//! The sans-IO Harness adapter state-machine contract and versioned state serialization.
//!
//! Each Harness adapter implements [`Adapter`]: raw output bytes from the holder spool,
//! [`Command`]s from Steady, and [`ClockTick`]s go in; [`AdapterOutput`]s (Harness events,
//! bytes to write to stdin, and process-exit requests) come out through
//! [`Adapter::poll_output`].
//!
//! An adapter's complete internal state—including partial wire lines and outstanding
//! request ids—serializes into a self-describing, versioned [`StateBlob`] so Steady can
//! commit it atomically alongside the holder spool cursor and Thread log entries and resume
//! without loss after a `kill -9`.

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::capabilities::{
    Capabilities, HarnessVersion, NativeSessionSynthesis, TestedVersionRange,
};
use crate::command::{Attachment, Command, CommandId};
use crate::event::{BackgroundWorkId, Event, EventKind, SubagentScope};
use crate::launch::{
    HeadlessLaunchRequest, LaunchError, LaunchSpec, OneShotLaunchRequest, OutputError, ProbeKind,
    ProbeLaunchRequest, ProbeReport, SignInLaunchRequest,
};
use crate::model_option::DeclaredModelOptions;
use crate::pi::PiEntries;
use crate::request::{self, AnswerError, QuestionAnswer, RequestId};

/// Current outer envelope version of [`StateBlob`].
pub const STATE_BLOB_ENVELOPE_VERSION: u32 = 1;

/// Which output stream of a Harness process produced a chunk of bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputStream {
    /// Standard output (the primary structured wire stream for Claude, pi, and ACP).
    Stdout,
    /// Standard error (diagnostics or crash output kept separate from stdout).
    Stderr,
}

/// A sans-IO clock reading passed into [`Adapter::tick`], represented as signed
/// milliseconds since the Unix epoch so stored deadlines survive Steady restarts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClockTick(pub i64);

impl ClockTick {
    /// Creates a clock tick from milliseconds since the Unix epoch.
    pub const fn from_unix_millis(unix_millis: i64) -> Self {
        Self(unix_millis)
    }

    /// Returns milliseconds since the Unix epoch.
    pub const fn unix_millis(self) -> i64 {
        self.0
    }

    /// Reads the current system clock as a [`ClockTick`].
    ///
    /// Adapters themselves never call this; Steady and drivers pass ticks in so adapters
    /// remain deterministic and sans-IO.
    pub fn now() -> Self {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(duration) => Self(i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)),
            Err(before_epoch) => {
                let millis = i64::try_from(before_epoch.duration().as_millis()).unwrap_or(i64::MAX);
                Self(-millis)
            }
        }
    }

    /// Adds `duration` to this tick, returning `None` on overflow.
    pub fn checked_add(self, duration: Duration) -> Option<Self> {
        let delta = i64::try_from(duration.as_millis()).ok()?;
        self.0.checked_add(delta).map(Self)
    }

    /// Returns the elapsed duration from `earlier` to `self`, or `None` if `self < earlier`.
    pub fn duration_since(self, earlier: Self) -> Option<Duration> {
        let diff = i128::from(self.0) - i128::from(earlier.0);
        if diff < 0 {
            return None;
        }
        u64::try_from(diff).ok().map(Duration::from_millis)
    }
}

/// Raw bytes an [`Adapter`] asks to write to the Harness process's stdin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteBytes {
    /// Steady's [`CommandId`] when these bytes fulfill a [`Command`], allowing the holder
    /// to write them exactly once across restarts. `None` for protocol-internal traffic
    /// initiated by the adapter (such as handshake frames).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_id: Option<CommandId>,
    /// Exact bytes to write to stdin.
    pub bytes: Vec<u8>,
}

/// Which settings an [`Adapter`] can give its Harness at launch. It may be able to change them
/// later too, which its capabilities say.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LaunchSettings {
    /// [`HeadlessLaunchRequest::model`].
    pub model: bool,
    /// [`HeadlessLaunchRequest::effort`].
    pub effort: bool,
    /// [`HeadlessLaunchRequest::model_options`].
    pub model_options: bool,
}

/// A request from an [`Adapter`] to end the running Harness process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitRequest {
    /// Human-readable explanation of why the process should stop.
    pub reason: String,
    /// When `true`, terminate immediately (hard kill) instead of requesting a graceful exit.
    #[serde(default)]
    pub force: bool,
}

/// One output emitted by an [`Adapter`], drained in FIFO order via [`Adapter::poll_output`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AdapterOutput {
    /// A normalized Harness event for Steady core.
    Event {
        /// The emitted event.
        event: Event,
    },
    /// Raw bytes to write to the Harness process's stdin.
    WriteBytes(WriteBytes),
    /// Request that Steady (through the holder) terminate the Harness process.
    RequestExit(ExitRequest),
    /// A running pi's session entries, which
    /// [`PiAdapter::request_entries`](crate::pi::PiAdapter::request_entries) asked for.
    Entries(PiEntries),
}

impl AdapterOutput {
    /// Wraps a Harness [`Event`] as an [`AdapterOutput`].
    pub fn event(event: Event) -> Self {
        Self::Event { event }
    }

    /// Creates a [`WriteBytes`] output associated with a Steady [`CommandId`].
    pub fn write_for_command(command_id: CommandId, bytes: impl Into<Vec<u8>>) -> Self {
        Self::WriteBytes(WriteBytes {
            command_id: Some(command_id),
            bytes: bytes.into(),
        })
    }

    /// Creates a [`WriteBytes`] output for protocol-internal traffic with no [`CommandId`].
    pub fn write_protocol(bytes: impl Into<Vec<u8>>) -> Self {
        Self::WriteBytes(WriteBytes {
            command_id: None,
            bytes: bytes.into(),
        })
    }

    /// Creates a [`RequestExit`](Self::RequestExit) output.
    pub fn request_exit(reason: impl Into<String>, force: bool) -> Self {
        Self::RequestExit(ExitRequest {
            reason: reason.into(),
            force,
        })
    }
}

/// Error returned when saving or restoring a versioned [`StateBlob`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StateError {
    /// The blob's outer envelope version is not supported by this build.
    UnsupportedEnvelopeVersion {
        /// The envelope version this build expects.
        expected: u32,
        /// The envelope version found in the blob.
        found: u32,
    },
    /// The blob was produced by a different adapter than the one restoring it.
    AdapterMismatch {
        /// The adapter id attempting to restore.
        expected: String,
        /// The adapter id recorded in the blob.
        found: String,
    },
    /// The blob's adapter state schema version is not supported by this adapter.
    UnsupportedStateVersion {
        /// The adapter id recorded in the blob.
        adapter_id: String,
        /// The state schema version expected by the adapter.
        expected: u32,
        /// The state schema version found in the blob.
        found: u32,
    },
    /// The serialized byte representation is malformed.
    InvalidFormat(String),
    /// The adapter-specific payload could not be decoded.
    InvalidPayload(String),
    /// Serializing state into a blob or bytes failed.
    EncodeFailed(String),
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedEnvelopeVersion { expected, found } => write!(
                f,
                "unsupported state blob envelope version {found} (expected {expected})"
            ),
            Self::AdapterMismatch { expected, found } => {
                write!(
                    f,
                    "state blob belongs to adapter {found:?}, expected {expected:?}"
                )
            }
            Self::UnsupportedStateVersion {
                adapter_id,
                expected,
                found,
            } => write!(
                f,
                "unsupported state version {found} for adapter {adapter_id:?} (expected {expected})"
            ),
            Self::InvalidFormat(err) => write!(f, "malformed state blob bytes: {err}"),
            Self::InvalidPayload(err) => write!(f, "invalid adapter state payload: {err}"),
            Self::EncodeFailed(err) => write!(f, "failed to encode adapter state: {err}"),
        }
    }
}

impl std::error::Error for StateError {}

/// A versioned, self-describing snapshot of an [`Adapter`]'s full internal state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateBlob {
    /// Envelope format version (currently [`STATE_BLOB_ENVELOPE_VERSION`]).
    pub envelope_version: u32,
    /// Identifier of the adapter that produced this blob (matches [`Adapter::ID`]).
    pub adapter_id: String,
    /// Adapter-specific state schema version (matches [`Adapter::STATE_VERSION`]).
    pub state_version: u32,
    /// Serialized adapter state payload.
    pub payload: Value,
}

impl StateBlob {
    /// Encodes `state` into a versioned [`StateBlob`] tagged with `adapter_id` and
    /// `state_version`.
    pub fn encode<T: Serialize>(
        adapter_id: &str,
        state_version: u32,
        state: &T,
    ) -> Result<Self, StateError> {
        let payload =
            serde_json::to_value(state).map_err(|err| StateError::EncodeFailed(err.to_string()))?;
        Ok(Self {
            envelope_version: STATE_BLOB_ENVELOPE_VERSION,
            adapter_id: adapter_id.to_owned(),
            state_version,
            payload,
        })
    }

    /// Validates that this blob uses [`STATE_BLOB_ENVELOPE_VERSION`] and belongs to
    /// `expected_adapter_id`, returning its adapter-specific `state_version`.
    ///
    /// Adapters supporting multiple state versions can call this before matching on the
    /// returned version and calling [`decode_payload`](Self::decode_payload).
    pub fn validate_adapter(&self, expected_adapter_id: &str) -> Result<u32, StateError> {
        if self.envelope_version != STATE_BLOB_ENVELOPE_VERSION {
            return Err(StateError::UnsupportedEnvelopeVersion {
                expected: STATE_BLOB_ENVELOPE_VERSION,
                found: self.envelope_version,
            });
        }
        if self.adapter_id != expected_adapter_id {
            return Err(StateError::AdapterMismatch {
                expected: expected_adapter_id.to_owned(),
                found: self.adapter_id.clone(),
            });
        }
        Ok(self.state_version)
    }

    /// Decodes the raw `payload` as `T` without re-checking header fields.
    pub fn decode_payload<T: DeserializeOwned>(&self) -> Result<T, StateError> {
        serde_json::from_value(self.payload.clone())
            .map_err(|err| StateError::InvalidPayload(err.to_string()))
    }

    /// Validates envelope version, adapter id, and exact state version, then decodes the
    /// adapter-specific payload as `T`.
    pub fn decode<T: DeserializeOwned>(
        &self,
        expected_adapter_id: &str,
        expected_state_version: u32,
    ) -> Result<T, StateError> {
        let found_version = self.validate_adapter(expected_adapter_id)?;
        if found_version != expected_state_version {
            return Err(StateError::UnsupportedStateVersion {
                adapter_id: self.adapter_id.clone(),
                expected: expected_state_version,
                found: found_version,
            });
        }
        self.decode_payload()
    }

    /// Serializes this blob into UTF-8 JSON bytes suitable for durable storage.
    pub fn to_bytes(&self) -> Result<Vec<u8>, StateError> {
        serde_json::to_vec(self).map_err(|err| StateError::EncodeFailed(err.to_string()))
    }

    /// Parses a [`StateBlob`] from durable bytes and verifies its envelope version.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, StateError> {
        let blob: Self = serde_json::from_slice(bytes)
            .map_err(|err| StateError::InvalidFormat(err.to_string()))?;
        if blob.envelope_version != STATE_BLOB_ENVELOPE_VERSION {
            return Err(StateError::UnsupportedEnvelopeVersion {
                expected: STATE_BLOB_ENVELOPE_VERSION,
                found: blob.envelope_version,
            });
        }
        Ok(blob)
    }
}

/// Sans-IO state-machine contract implemented by every Harness adapter.
///
/// An adapter performs no I/O and never spawns processes (ADR 0014). Callers feed output
/// bytes from the Harness process, [`Command`]s from Steady, and [`ClockTick`]s, then drain
/// [`AdapterOutput`]s in order via [`poll_output`](Self::poll_output).
pub trait Adapter: Sized {
    /// Stable identifier for this adapter (for example `"claude"`, `"pi"`, or `"acp"`).
    const ID: &'static str;

    /// Current state schema version emitted by [`save_state`](Self::save_state).
    ///
    /// A Harness process can outlive the Steady that started it, and Steady ends one whose state
    /// it can't restore. So a change to the saved shape of any persisted field needs one of:
    ///
    /// - backward-compatible deserialization, such as `#[serde(default)]` on a new field, or
    ///   `#[serde(alias)]` on a renamed one; or
    /// - a higher version, with a new frozen state of it. Steady ends the processes of each older
    ///   version that [`restore_state`](Self::restore_state) no longer reads.
    ///
    /// `tests/adapters.rs` checks this against the frozen states in `tests/state_blobs/`. It also
    /// fails when a restored state saves an old value another way, such as under the new name of a
    /// renamed field, until its entry's `migrate` says that this is meant. Delete the frozen
    /// states of a version only when `restore_state` is meant to stop reading it.
    ///
    /// The check covers only what a frozen state holds. So a new persisted field or variant comes
    /// with another frozen state, `v<version>-<what it is>.json`, that has it set.
    const STATE_VERSION: u32;

    /// Capabilities statically implemented by this adapter.
    fn static_capabilities(&self) -> Capabilities;

    /// The settings that a [headless launch](Self::headless_launch_spec) can have. The adapter
    /// refuses to launch with any other. One that it has no capability to change during a session,
    /// such as [`Capability::SetModel`](crate::capabilities::Capability::SetModel), takes a new
    /// process to change.
    fn launch_settings(&self) -> LaunchSettings {
        LaunchSettings::default()
    }

    /// The options that this Harness can have, over all its models, for use before a session has
    /// [reported](crate::event::EventKind::ModelOptionsChanged) those of its own.
    ///
    /// An adapter that has any takes them [at launch](LaunchSettings::model_options), or during a
    /// session with
    /// [`Capability::SetModelOption`](crate::capabilities::Capability::SetModelOption).
    fn model_options(&self) -> DeclaredModelOptions {
        DeclaredModelOptions::default()
    }

    /// Range of upstream Harness versions this adapter has been tested against.
    fn tested_versions(&self) -> TestedVersionRange;

    /// Whether this adapter accepts native sessions synthesized by Stead.
    ///
    /// All v1 adapters report [`NativeSessionSynthesis::Unsupported`].
    fn native_session_synthesis(&self) -> NativeSessionSynthesis {
        NativeSessionSynthesis::Unsupported
    }

    /// Produces a plain-data [`LaunchSpec`] for a new, resumed or natively forked headless
    /// Harness session.
    fn headless_launch_spec(
        &self,
        request: &HeadlessLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError>;

    /// Produces the [`LaunchSpec`] of the Harness's own TUI, for a sign-in Terminal.
    fn sign_in_launch_spec(
        &self,
        request: &SignInLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        let _ = request;
        Err(LaunchError::Unsupported("sign-in".to_owned()))
    }

    /// Produces the [`LaunchSpec`] of a process that generates one text and exits.
    fn one_shot_launch_spec(
        &self,
        request: &OneShotLaunchRequest,
    ) -> Result<LaunchSpec, LaunchError> {
        let _ = request;
        Err(LaunchError::Unsupported(
            "one-shot text generation".to_owned(),
        ))
    }

    /// Extracts the generated text from everything a
    /// [one-shot](Self::one_shot_launch_spec) wrote to stdout.
    fn parse_one_shot(&self, stdout: &[u8]) -> Result<String, OutputError> {
        let _ = stdout;
        Err(OutputError::Unsupported(
            "one-shot text generation".to_owned(),
        ))
    }

    /// Produces the [`LaunchSpec`] of a process that asks the Harness about itself and exits.
    fn probe_launch_spec(&self, request: &ProbeLaunchRequest) -> Result<LaunchSpec, LaunchError> {
        Err(LaunchError::Unsupported(format!(
            "{:?} probe",
            request.probe
        )))
    }

    /// Bytes to write to a [probe's](Self::probe_launch_spec) stdin before closing it. Empty for
    /// probes that need no input.
    fn probe_stdin(&self, probe: ProbeKind) -> Vec<u8> {
        let _ = probe;
        Vec::new()
    }

    /// Extracts the answer from everything a [probe](Self::probe_launch_spec) wrote to stdout.
    ///
    /// By default the first semantic version in the output answers a version probe.
    fn parse_probe(&self, probe: ProbeKind, stdout: &[u8]) -> Result<ProbeReport, OutputError> {
        match probe {
            ProbeKind::Version => HarnessVersion::find_in(&String::from_utf8_lossy(stdout))
                .map(|version| ProbeReport::Version {
                    version: version.to_string(),
                })
                .ok_or_else(|| OutputError::Malformed("it has no version".to_owned())),
            ProbeKind::Usage => Err(OutputError::Unsupported("Usage probe".to_owned())),
            ProbeKind::Models => Err(OutputError::Unsupported("Models probe".to_owned())),
        }
    }

    /// Encodes a file's contents as an attachment that goes into a prompt itself, or returns
    /// `None` for a media type that the Harness only takes as a path.
    ///
    /// The adapter reads no files, so the caller does. Until the adapter
    /// [knows](Self::knows_native_attachments) what the session takes, the answer can be `None` for
    /// a media type that the Harness takes after all.
    fn native_attachment(&self, media_type: &str, contents: &[u8]) -> Option<Attachment> {
        let _ = (media_type, contents);
        None
    }

    /// Whether [`native_attachment`](Self::native_attachment) can tell yet what the session takes.
    ///
    /// Where the Harness says so itself, that is once it has. A caller with a file for a message
    /// keeps the message until then. It must come without anything being sent first.
    fn knows_native_attachments(&self) -> bool {
        true
    }

    /// The approval requests and questions still waiting for an answer, oldest first, as the
    /// events that opened them.
    ///
    /// They are part of the [saved state](Self::save_state), so Steady can ask the user again
    /// after a restart even when the Harness doesn't. An adapter without approvals or questions
    /// returns an empty list.
    fn open_requests(&self) -> Vec<Event>;

    /// The id of the entry that a running Subagent has, or would get, in the
    /// [Background work](EventKind::BackgroundWorkChanged) that the Harness reports.
    fn work_of_subagent(&self, subagent: &SubagentScope) -> BackgroundWorkId {
        BackgroundWorkId::new(subagent.as_str())
    }

    /// Checks answers to an open question, so that Steady can refuse them before it records
    /// them. Whatever is wrong with them, the question stays open.
    ///
    /// The adapter checks a [`CommandBody::AnswerQuestion`] the same way, and only reports a
    /// [`Notice`](EventKind::Notice) if that fails. Implementations add what only their Harness
    /// asks for in [`check_own_rules`](Self::check_own_rules).
    ///
    /// [`CommandBody::AnswerQuestion`]: crate::command::CommandBody::AnswerQuestion
    fn check_answers(
        &self,
        request_id: &RequestId,
        answers: &[QuestionAnswer],
    ) -> Result<(), AnswerError> {
        let asked = self
            .open_requests()
            .into_iter()
            .find_map(|event| match event.kind {
                EventKind::QuestionAsked {
                    request_id: open,
                    questions,
                    ..
                } if open == *request_id => Some(questions),
                _ => None,
            });
        request::check_answers(&asked.ok_or(AnswerError::NotOpen)?, answers)?;
        self.check_own_rules(request_id, answers)
    }

    /// The part of [`check_answers`](Self::check_answers) that only this Harness asks for, such
    /// as a text that has to be a number. It gets answers that fit the question otherwise, and
    /// refuses one with [`AnswerError::Refused`].
    fn check_own_rules(
        &self,
        request_id: &RequestId,
        answers: &[QuestionAnswer],
    ) -> Result<(), AnswerError> {
        let _ = (request_id, answers);
        Ok(())
    }

    /// Feeds raw bytes read from the Harness process's stdout or stderr.
    fn feed_output(&mut self, stream: OutputStream, bytes: &[u8]);

    /// Feeds a [`Command`] from Steady into the adapter.
    ///
    /// For a command it doesn't support, the adapter writes nothing and emits a
    /// [`Notice`](crate::event::EventKind::Notice).
    fn handle_command(&mut self, command: Command);

    /// The commands the adapter keeps for later: it has written nothing for them yet, and may
    /// still. They are part of the [saved state](Self::save_state).
    ///
    /// When the process ends first, the Harness never got them. So Steady can give them to the
    /// next one.
    fn held_commands(&self) -> Vec<CommandId> {
        Vec::new()
    }

    /// Whether the Harness has started a Turn of its own in the current session, so there is a
    /// session to resume. An adapter that makes up a Turn for a message the Harness never took
    /// (such as a refused prompt or a handled command) leaves this `false`.
    fn has_saved_session(&self) -> bool {
        true
    }

    /// Whether this adapter has already emitted [`AdapterOutput::RequestExit`] for the current
    /// process and is waiting for it to exit.
    ///
    /// Persisted across [`save_state`](Self::save_state) / [`restore_state`](Self::restore_state)
    /// so Steady still terminates the holder if it restarts between committing the batch that
    /// emitted `RequestExit` and signalling the holder.
    fn exit_requested(&self) -> bool {
        false
    }

    /// Advances the adapter's logical clock to `now`.
    fn tick(&mut self, now: ClockTick);

    /// Returns the next [`ClockTick`] at which this adapter wants [`tick`](Self::tick)
    /// called, if any deadline or timer is armed.
    fn next_tick(&self) -> Option<ClockTick> {
        None
    }

    /// Notifies the adapter that `stream` reached EOF (the Harness closed the pipe or exited).
    fn finish_output(&mut self, stream: OutputStream) {
        let _ = stream;
    }

    /// Pops the next queued [`AdapterOutput`], or returns `None` when none remain.
    fn poll_output(&mut self) -> Option<AdapterOutput>;

    /// Drains every currently queued [`AdapterOutput`] in order.
    fn drain_outputs(&mut self) -> Vec<AdapterOutput> {
        let mut outputs = Vec::new();
        while let Some(output) = self.poll_output() {
            outputs.push(output);
        }
        outputs
    }

    /// Serializes this adapter's complete internal state into a versioned [`StateBlob`].
    fn save_state(&self) -> Result<StateBlob, StateError>;

    /// Restores an adapter instance from a versioned [`StateBlob`].
    fn restore_state(blob: &StateBlob) -> Result<Self, StateError>;
}
