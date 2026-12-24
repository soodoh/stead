//! Scriptable fake coding-agent Harness speaking deterministic wire protocols over stdio
//! for Steady's integration, holder, and durability tests.
#![deny(missing_docs)]

mod cli;
mod engine;
mod log;
mod scenario;

pub use cli::{
    CliOptions, ConfigError, DEFAULT_SESSION_ID, ENV_SCENARIO_JSON, ENV_SCENARIO_PATH,
    ENV_STDIN_LOG, SessionFlag,
};
pub use engine::{RunError, run};
pub use log::{StdinFrameKind, StdinLogEntry, read_stdin_log};
pub use scenario::{
    Action, BurstSpec, DEFAULT_CLAUDE_MODEL, DEFAULT_CLAUDE_VERSION, HoldSpec, InitializeSpec,
    Scenario, TurnOutcomeSpec, TurnResultSpec, TurnSpec, WireProtocol,
};
