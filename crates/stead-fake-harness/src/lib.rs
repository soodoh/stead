//! Scriptable fake coding-agent Harness speaking deterministic wire protocols over stdio
//! for Steady's integration, holder, and durability tests.
#![deny(missing_docs)]

pub mod cli;
pub mod engine;
pub mod log;
pub mod scenario;

pub use cli::{
    CliOptions, ConfigError, DEFAULT_SESSION_ID, ENV_SCENARIO_JSON, ENV_SCENARIO_PATH,
    ENV_STDIN_LOG, SessionFlag,
};
pub use engine::{RunError, run};
pub use log::{
    StdinFrameKind, StdinLogEntry, StdinLogger, extract_user_prompt_text, read_stdin_log,
};
pub use scenario::{
    Action, DEFAULT_CLAUDE_MODEL, DEFAULT_CLAUDE_VERSION, InitializeSpec, Scenario,
    TurnOutcomeSpec, TurnResultSpec, TurnSpec, WireProtocol,
};
