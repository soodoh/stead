//! Command-line argument parsing and scenario config resolution for `stead-fake-harness`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::scenario::Scenario;

/// Environment variable pointing to a scenario JSON file on disk.
pub const ENV_SCENARIO_PATH: &str = "STEAD_FAKE_HARNESS_SCENARIO";

/// Environment variable holding an inline JSON scenario document.
pub const ENV_SCENARIO_JSON: &str = "STEAD_FAKE_HARNESS_SCENARIO_JSON";

/// Environment variable overriding the output path of the stdin frame log.
pub const ENV_STDIN_LOG: &str = "STEAD_FAKE_HARNESS_STDIN_LOG";

/// Default fallback session id when neither CLI flags nor the scenario supply one.
pub const DEFAULT_SESSION_ID: &str = "00000000-0000-4000-8000-000000000000";

/// How the session id was supplied on the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionFlag {
    /// Neither `--session-id` nor `--resume` was passed.
    Unspecified,
    /// Started a new session with `--session-id <id>`.
    New {
        /// Caller-supplied session id.
        session_id: String,
    },
    /// Resumed an existing session with `-r <id>` / `--resume <id>`.
    Resume {
        /// Session id being resumed.
        session_id: String,
    },
}

/// Parsed command-line options accepted by `stead-fake-harness`.
///
/// Supports both `stead-fake-harness`'s own flags (`--scenario`, `--scenario-json`,
/// `--stdin-log`) and Claude Code's M1 headless flags (`-p`, `--session-id`, `--resume`,
/// `--output-format`, `--input-format`, `--include-partial-messages`,
/// `--replay-user-messages`, and standard permission/model flags) so the binary can be
/// placed on `PATH` as `claude`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOptions {
    /// Print `stead-fake-harness <version>` and exit `0`.
    pub show_version: bool,
    /// How `--session-id` or `--resume` was passed.
    pub session_flag: SessionFlag,
    /// Whether `-p` / `--print` was passed.
    pub print_mode: bool,
    /// Whether `--include-partial-messages` was passed.
    pub include_partial_messages: bool,
    /// Whether `--replay-user-messages` was passed.
    pub replay_user_messages: bool,
    /// Explicit scenario file path from `--scenario`.
    pub scenario_path: Option<PathBuf>,
    /// Inline scenario JSON from `--scenario-json`.
    pub scenario_json: Option<String>,
    /// Explicit stdin log file path from `--stdin-log`.
    pub stdin_log: Option<PathBuf>,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            show_version: false,
            session_flag: SessionFlag::Unspecified,
            print_mode: false,
            include_partial_messages: false,
            replay_user_messages: false,
            scenario_path: None,
            scenario_json: None,
            stdin_log: None,
        }
    }
}

/// Error returned when parsing CLI flags or loading a [`Scenario`].
#[derive(Debug)]
pub enum ConfigError {
    /// Invalid or conflicting CLI flags.
    InvalidArgs(String),
    /// No scenario was supplied via CLI flag, environment variable, or `$STEAD_HOME/fake-harness.json`.
    MissingScenario,
    /// Reading a scenario file failed.
    ReadScenario {
        /// Path that failed to read.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Parsing scenario JSON failed.
    ParseScenario(serde_json::Error),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArgs(msg) => write!(f, "invalid arguments: {msg}"),
            Self::MissingScenario => write!(
                f,
                "no scenario configured (pass --scenario <path>, --scenario-json <json>, or set {ENV_SCENARIO_PATH})"
            ),
            Self::ReadScenario { path, source } => {
                write!(f, "failed to read scenario {}: {source}", path.display())
            }
            Self::ParseScenario(err) => write!(f, "failed to parse scenario JSON: {err}"),
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ReadScenario { source, .. } => Some(source),
            Self::ParseScenario(err) => Some(err),
            Self::InvalidArgs(_) | Self::MissingScenario => None,
        }
    }
}

impl CliOptions {
    /// Parses CLI arguments (excluding `argv[0]`).
    pub fn parse<I, S>(args: I) -> Result<Self, ConfigError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let args: Vec<String> = args.into_iter().map(|s| s.as_ref().to_owned()).collect();
        let mut opts = Self::default();
        let mut new_session_id: Option<String> = None;
        let mut resume_session_id: Option<String> = None;
        let mut fork_session = false;

        let mut i = 0;
        while i < args.len() {
            let arg = &args[i];
            if arg == "--version" || arg == "-v" {
                opts.show_version = true;
                return Ok(opts);
            } else if arg == "-p" || arg == "--print" {
                opts.print_mode = true;
            } else if arg == "--include-partial-messages" {
                opts.include_partial_messages = true;
            } else if arg == "--replay-user-messages" {
                opts.replay_user_messages = true;
            } else if arg == "--fork-session" {
                fork_session = true;
            } else if let Some(val) = take_opt(&args, &mut i, "--scenario")? {
                opts.scenario_path = Some(PathBuf::from(val));
            } else if let Some(val) = take_opt(&args, &mut i, "--scenario-json")? {
                opts.scenario_json = Some(val);
            } else if let Some(val) = take_opt(&args, &mut i, "--stdin-log")? {
                opts.stdin_log = Some(PathBuf::from(val));
            } else if let Some(val) = take_opt(&args, &mut i, "--session-id")? {
                if val.is_empty() {
                    return Err(ConfigError::InvalidArgs(
                        "--session-id requires a non-empty value".to_owned(),
                    ));
                }
                new_session_id = Some(val);
            } else if let Some(val) = take_opt_alias(&args, &mut i, "--resume", "-r")? {
                if val.is_empty() {
                    return Err(ConfigError::InvalidArgs(
                        "--resume requires a non-empty value".to_owned(),
                    ));
                }
                resume_session_id = Some(val);
            } else if let Some(val) = take_opt(&args, &mut i, "--output-format")? {
                if val != "stream-json" {
                    return Err(ConfigError::InvalidArgs(format!(
                        "unsupported --output-format {val:?} (expected \"stream-json\")"
                    )));
                }
            } else if let Some(val) = take_opt(&args, &mut i, "--input-format")? {
                if val != "stream-json" {
                    return Err(ConfigError::InvalidArgs(format!(
                        "unsupported --input-format {val:?} (expected \"stream-json\")"
                    )));
                }
            } else if is_known_claude_value_flag(arg) {
                if !arg.contains('=') {
                    if i + 1 >= args.len() {
                        return Err(ConfigError::InvalidArgs(format!(
                            "flag {arg} requires a value"
                        )));
                    }
                    i += 1;
                }
            } else if is_known_claude_bool_flag(arg) {
                // Accepted for drop-in compatibility when invoked as `claude`.
            } else {
                return Err(ConfigError::InvalidArgs(format!("unknown flag {arg:?}")));
            }
            i += 1;
        }

        opts.session_flag = match (new_session_id, resume_session_id) {
            (Some(_), Some(_)) if !fork_session => {
                return Err(ConfigError::InvalidArgs(
                    "--session-id and --resume cannot be combined without --fork-session"
                        .to_owned(),
                ));
            }
            (Some(session_id), _) => SessionFlag::New { session_id },
            (None, Some(session_id)) => SessionFlag::Resume { session_id },
            (None, None) => SessionFlag::Unspecified,
        };

        Ok(opts)
    }

    /// Resolves the [`Scenario`] from CLI flags or environment variables.
    pub fn load_scenario(&self, env: &BTreeMap<String, String>) -> Result<Scenario, ConfigError> {
        if let Some(inline) = &self.scenario_json {
            return serde_json::from_str(inline).map_err(ConfigError::ParseScenario);
        }
        if let Some(path) = &self.scenario_path {
            return read_scenario_file(path);
        }
        if let Some(inline) = env.get(ENV_SCENARIO_JSON)
            && !inline.is_empty()
        {
            return serde_json::from_str(inline).map_err(ConfigError::ParseScenario);
        }
        if let Some(path) = env.get(ENV_SCENARIO_PATH)
            && !path.is_empty()
        {
            return read_scenario_file(Path::new(path));
        }
        if let Some(stead_home) = env.get("STEAD_HOME")
            && !stead_home.is_empty()
        {
            let candidate = Path::new(stead_home).join("fake-harness.json");
            if candidate.exists() {
                return read_scenario_file(&candidate);
            }
        }
        Err(ConfigError::MissingScenario)
    }

    /// Resolves the effective session id and whether it is a resumed session.
    pub fn effective_session(&self, scenario: &Scenario) -> (String, bool) {
        match &self.session_flag {
            SessionFlag::New { session_id } => (session_id.clone(), false),
            SessionFlag::Resume { session_id } => (session_id.clone(), true),
            SessionFlag::Unspecified => (
                scenario
                    .session_id
                    .clone()
                    .unwrap_or_else(|| DEFAULT_SESSION_ID.to_owned()),
                false,
            ),
        }
    }

    /// Resolves the effective stdin log path, if any.
    pub fn effective_stdin_log(
        &self,
        scenario: &Scenario,
        env: &BTreeMap<String, String>,
    ) -> Option<PathBuf> {
        if let Some(path) = &self.stdin_log {
            return Some(path.clone());
        }
        if let Some(path) = env.get(ENV_STDIN_LOG)
            && !path.is_empty()
        {
            return Some(PathBuf::from(path));
        }
        scenario.stdin_log.clone()
    }
}

fn read_scenario_file(path: &Path) -> Result<Scenario, ConfigError> {
    let bytes = std::fs::read(path).map_err(|source| ConfigError::ReadScenario {
        path: path.to_path_buf(),
        source,
    })?;
    serde_json::from_slice(&bytes).map_err(ConfigError::ParseScenario)
}

fn take_opt(args: &[String], index: &mut usize, name: &str) -> Result<Option<String>, ConfigError> {
    let arg = &args[*index];
    if arg == name {
        if *index + 1 >= args.len() {
            return Err(ConfigError::InvalidArgs(format!(
                "flag {name} requires a value"
            )));
        }
        *index += 1;
        Ok(Some(args[*index].clone()))
    } else if let Some(rest) = arg.strip_prefix(name).and_then(|r| r.strip_prefix('=')) {
        Ok(Some(rest.to_owned()))
    } else {
        Ok(None)
    }
}

fn take_opt_alias(
    args: &[String],
    index: &mut usize,
    long: &str,
    short: &str,
) -> Result<Option<String>, ConfigError> {
    if let Some(val) = take_opt(args, index, long)? {
        return Ok(Some(val));
    }
    take_opt(args, index, short)
}

fn is_known_claude_bool_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--verbose"
            | "--bare"
            | "--safe-mode"
            | "--dangerously-skip-permissions"
            | "--allow-dangerously-skip-permissions"
            | "--no-session-persistence"
            | "--strict-mcp-config"
            | "--forward-subagent-text"
            | "--include-hook-events"
            | "--await-initialize"
            | "--disable-slash-commands"
            | "--no-chrome"
            | "--no-optional-locks"
            | "-c"
            | "--continue"
    )
}

fn is_known_claude_value_flag(arg: &str) -> bool {
    let flag = arg.split('=').next().unwrap_or(arg);
    matches!(
        flag,
        "--permission-mode"
            | "--permission-prompt-tool"
            | "--permission-prompts"
            | "--model"
            | "--fallback-model"
            | "--effort"
            | "--thinking"
            | "--max-thinking-tokens"
            | "--thinking-display"
            | "--max-turns"
            | "--max-budget-usd"
            | "--mcp-config"
            | "--setting-sources"
            | "--settings"
            | "--managed-settings"
            | "--system-prompt"
            | "--append-system-prompt"
            | "--add-dir"
            | "--tools"
            | "--allowedTools"
            | "--allowed-tools"
            | "--disallowedTools"
            | "--disallowed-tools"
            | "--agent"
            | "--agents"
            | "--plugin-dir"
            | "--resume-session-at"
            | "--json-schema"
            | "--debug-file"
    )
}
