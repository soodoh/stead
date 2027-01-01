//! Scriptable fake coding-agent Harness speaking deterministic wire protocols over stdio
//! for Steady's integration, holder, and durability tests.
#![deny(missing_docs)]

mod acp;
mod cli;
mod engine;
mod log;
mod mcp;
mod pi;
mod scenario;

pub use cli::{
    CliOptions, ConfigError, DEFAULT_SESSION_ID, ENV_LAUNCH_LOG, ENV_SCENARIO_JSON,
    ENV_SCENARIO_PATH, ENV_STDIN_LOG, SessionFlag,
};
pub use engine::{RunError, run};
pub use log::{
    LaunchLogEntry, StdinFrameKind, StdinLogEntry, read_launch_log, read_stdin_log, record_launch,
};
pub use scenario::{
    AcpConfigSpec, Action, ApprovalSpec, BurstSpec, DEFAULT_ACP_VERSION, DEFAULT_CLAUDE_MODEL,
    DEFAULT_CLAUDE_VERSION, DEFAULT_PI_MODEL, DEFAULT_PI_PROVIDER, DEFAULT_PI_VERSION, DialogSpec,
    HoldSpec, InitializeSpec, McpCallSpec, ModelOptionSpec, OneShotSpec, PiConfigSpec,
    PiExtensionCompaction, PlanEntrySpec, Scenario, SignInSpec, SubagentSpec, TurnOutcomeSpec,
    TurnResultSpec, TurnSpec, TurnUsageSpec, WireProtocol,
};
