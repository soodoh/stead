//! The harness core: drives each coding-agent Harness natively, with ACP as the fallback
//! (ADR 0005). It depends on no other workspace crate and never spawns processes (ADR 0014).
//!
//! # Modules
//!
//! - [`event`]: Normalized Harness events, Subagent scopes, and Harness-native anchors.
//! - [`command`]: Steady-assigned commands and content blocks.
//! - [`request`]: Approval requests and questions, and their answers.
//! - [`instructions`]: Stead's fixed instructions text and prompt-block helpers.
//! - [`launch`]: Plain-data launch specifications for headless sessions, native Forks, sign-in
//!   TUIs, one-shot text generation and probes.
//! - [`model_option`]: The switches and choices that a Harness offers for some of its models.
//! - [`capabilities`]: Static and live-narrowed capabilities, access levels, tested version
//!   ranges, and the native session synthesis declaration seam.
//! - [`version_notice`]: Notices about Harness versions Stead wasn't tested with.
//! - [`reader`]: The session reader contract, for catch-up and Migration discovery.
//! - [`time`]: Instants that Harnesses report.
//! - [`adapter`]: The sans-IO [`Adapter`] state-machine contract and
//!   versioned [`StateBlob`] serialization.
//! - [`acp`]: The generic [`AcpAdapter`] for every Harness that speaks the Agent Client Protocol.
//! - [`catalogue`]: The Harnesses Stead knows, and how each is launched by default.
//! - [`claude`]: The native Claude Code [`ClaudeAdapter`] over stream-json and the control
//!   protocol, and the [`ClaudeReader`] of its Harness sessions.
//! - [`copilot`]: The [`CopilotReader`] of Copilot CLI's session files, for Migration.
//! - [`pi`]: The native pi [`PiAdapter`] over `pi --mode rpc` and the Stead pi extension, and
//!   the [`PiReader`] over pi's session tree.
//! - [`agy`]: The Antigravity [`AgyAdapter`] (layered on ACP v1) and the [`AgyReader`], which
//!   reads Antigravity's Harness sessions.
//! - [`codex`]: The [`CodexReader`] of Codex's rollout files, for Migration.
//! - [`gemini`]: The read-only [`GeminiReader`] of Gemini CLI's chat files, for Migration.
//! - [`opencode`]: The read-only [`OpencodeReader`] over opencode's SQLite database.
//! - `fake`: The fake Harnesses that offer model options, only with the feature `test-support`.
//! - [`driver`]: Thin async stream [`Driver`] generic over
//!   `tokio::io::AsyncRead` and `tokio::io::AsyncWrite`.
#![deny(missing_docs)]

pub mod acp;
pub mod adapter;
pub mod agy;
mod blocks;
pub mod capabilities;
pub mod catalogue;
pub mod claude;
pub mod codex;
pub mod command;
pub mod copilot;
pub mod driver;
pub mod event;
#[cfg(feature = "test-support")]
pub mod fake;
pub mod gemini;
mod id;
pub mod instructions;
mod jsonl;
pub mod launch;
pub mod model_option;
pub mod opencode;
pub mod pi;
pub mod reader;
pub mod request;
mod retry;
mod sqlite;
pub mod time;
mod tool_output;
pub mod version_notice;

pub use acp::AcpAdapter;
pub use adapter::{
    Adapter, AdapterOutput, ClockTick, ExitRequest, LaunchSettings, OutputStream,
    STATE_BLOB_ENVELOPE_VERSION, StateBlob, StateError, WriteBytes,
};
pub use agy::{AgyAdapter, AgyReader};
pub use capabilities::{
    AccessLevel, Capabilities, Capability, HarnessVersion, InvalidVersionRangeError,
    NativeSessionSynthesis, ParseVersionError, TestedVersionRange, VersionCheck,
};
pub use catalogue::{Harness, Protocol};
pub use claude::{ClaudeAdapter, ClaudeReader};
pub use codex::CodexReader;
pub use command::{Attachment, Command, CommandBody, CommandId, ContentBlock};
pub use copilot::CopilotReader;
pub use driver::{DEFAULT_READ_BUFFER_SIZE, Driver, DriverError, DriverEvent};
pub use event::{
    Anchor, AnchorKind, BackgroundWork, BackgroundWorkId, BackgroundWorkKind, BackgroundWorkReport,
    Cost, Event, EventKind, HarnessCommand, HarnessCommandKind, HarnessModel, MessageId,
    NativeSessionId, NoticeLevel, PlanContent, ReasoningId, SubagentOutcome, SubagentScope,
    SwitchCause, TodoItem, TodoStatus, ToolCallId, ToolCallStatus, ToolImage, ToolKind, TurnCause,
    TurnOutcome, WithdrawalOutcome,
};
pub use gemini::GeminiReader;
pub use launch::{
    AgyAuth, HeadlessLaunchRequest, HeadlessSession, HomeFile, LaunchError, LaunchProfile,
    LaunchSpec, McpServerSpec, OneShotLaunchRequest, OutputError, ProbeKind, ProbeLaunchRequest,
    ProbeReport, SignInLaunchRequest, StateFile, UsageWindow,
};
pub use model_option::{
    DeclaredModelOptions, ModelOption, ModelOptionChoice, ModelOptionValue, ReportedModelOption,
};
pub use opencode::OpencodeReader;
pub use pi::{PiAdapter, PiEntries, PiReader};
pub use reader::{
    DiscoveredSession, FlagReason, ForkOrigin, GrowthCheck, ParentLink, ReaderError, SessionEvent,
    SessionReader,
};
pub use request::{
    AnswerError, ApprovalOption, ApprovalOptionKind, OptionId, Question, QuestionAnswer,
    QuestionDefault, QuestionId, QuestionOption, RequestId, check_answers,
};
pub use time::Timestamp;
pub use tool_output::strip_image_data;
pub use version_notice::{SessionVersionNotice, UntestedHarnessNotice};
