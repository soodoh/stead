//! The harness core: drives each coding-agent Harness natively, with ACP as the fallback
//! (ADR 0005). It depends on no other workspace crate and never spawns processes (ADR 0014).
//!
//! # Modules
//!
//! - [`event`]: Normalized Harness events, Subagent scopes, and Harness-native anchors.
//! - [`command`]: Steady-assigned commands (`prompt` and `interrupt`) and content blocks.
//! - [`launch`]: Plain-data launch specifications for new and resumed headless sessions.
//! - [`capabilities`]: Static and live-narrowed capabilities, tested version ranges, and
//!   the native session synthesis declaration seam.
//! - [`adapter`]: The sans-IO [`Adapter`] state-machine contract and
//!   versioned [`StateBlob`] serialization.
//! - [`claude`]: The native Claude Code [`ClaudeAdapter`] over stream-json and the control
//!   protocol.
//! - [`driver`]: Thin async stream [`Driver`] generic over
//!   `tokio::io::AsyncRead` and `tokio::io::AsyncWrite`.
#![deny(missing_docs)]

pub mod adapter;
pub mod capabilities;
pub mod claude;
pub mod command;
pub mod driver;
pub mod event;
mod id;
pub mod launch;

pub use adapter::{
    Adapter, AdapterOutput, ClockTick, ExitRequest, OutputStream, STATE_BLOB_ENVELOPE_VERSION,
    StateBlob, StateError, WriteBytes,
};
pub use capabilities::{
    Capabilities, Capability, HarnessVersion, InvalidVersionRangeError, NativeSessionSynthesis,
    ParseVersionError, TestedVersionRange, VersionCheck,
};
pub use claude::ClaudeAdapter;
pub use command::{Attachment, Command, CommandBody, CommandId, ContentBlock};
pub use driver::{DEFAULT_READ_BUFFER_SIZE, Driver, DriverError, DriverEvent};
pub use event::{
    Anchor, AnchorKind, Event, EventKind, MessageId, NativeSessionId, ReasoningId, SubagentScope,
    ToolCallId, ToolCallStatus, ToolKind, TurnOutcome,
};
pub use launch::{HeadlessLaunchRequest, HeadlessSession, HomeFile, LaunchError, LaunchSpec};
