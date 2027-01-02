//! Command-line argument parsing and scenario config resolution for `stead-fake-harness`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::scenario::Scenario;

/// Environment variable pointing to a scenario JSON file on disk.
pub const ENV_SCENARIO_PATH: &str = "STEAD_FAKE_HARNESS_SCENARIO";

/// Environment variable holding an inline JSON scenario document.
pub const ENV_SCENARIO_JSON: &str = "STEAD_FAKE_HARNESS_SCENARIO_JSON";

/// Environment variable overriding the output path of the stdin frame log.
pub const ENV_STDIN_LOG: &str = "STEAD_FAKE_HARNESS_STDIN_LOG";

/// Environment variable overriding the output path of the launch record log.
pub const ENV_LAUNCH_LOG: &str = "STEAD_FAKE_HARNESS_LAUNCH_LOG";

/// Default fallback session id when neither CLI flags nor the scenario supply one.
pub const DEFAULT_SESSION_ID: &str = "00000000-0000-4000-8000-000000000000";

/// How the session id was supplied on the command line.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SessionFlag {
    /// Neither `--session-id` nor `--resume` was passed.
    #[default]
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

/// Effective session identity resolved from CLI flags and scenario defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedSession {
    pub(crate) id: String,
    pub(crate) resumed: bool,
}

/// Parsed command-line options accepted by `stead-fake-harness`.
///
/// Supports both `stead-fake-harness`'s own flags (`--scenario`, `--scenario-json`,
/// `--stdin-log`) and Claude Code's M1 headless flags (`-p`, `--session-id`, `--resume`,
/// `--output-format`, `--input-format`, `--include-partial-messages`,
/// `--replay-user-messages`, and standard permission/model flags) so the binary can be
/// placed on `PATH` as `claude`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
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
    /// Optional `--mode` flag passed for pi (`"rpc"` or `"json"` for one-shot).
    pub mode: Option<String>,
    /// Optional `--output-format` flag passed for Claude (`"stream-json"` or `"json"` for one-shot).
    pub output_format: Option<String>,
    /// Positional prompt supplied after `--` for one-shot invocations.
    pub prompt: Option<String>,
    /// Optional `--fork <parent>` parent session id passed for pi, or `--resume <parent>`
    /// paired with `--fork-session` for Claude.
    pub fork_from: Option<String>,
    /// Whether Claude's `--fork-session` flag was passed alongside `--resume <parent>`.
    pub fork_session: bool,
    /// Optional `--resume-session-at <anchor>` cut passed for Claude native Fork or Rewind.
    pub resume_session_at: Option<String>,
    /// Optional `--mcp-config <path-or-inline-json>` values in CLI order.
    pub mcp_configs: Vec<String>,
    /// Optional `--stead-mcp <inline-json>` value passed for Stead's pi extension.
    pub stead_mcp: Option<String>,
    /// Tools allowed by `--allowedTools` / `--allowed-tools` in CLI order.
    pub allowed_tools: Vec<String>,
    /// Tools denied by `--disallowedTools` / `--disallowed-tools` in CLI order.
    pub disallowed_tools: Vec<String>,
    /// The model from `--model`, which decides only which model options are offered.
    pub model: Option<String>,
    /// The model options set at launch, from each `--model-option <id>=<value as JSON>`.
    pub model_options: BTreeMap<String, Value>,
    /// Whether `--sign-in` was passed to run the interactive sign-in screen.
    pub sign_in: bool,
    /// Explicit scenario file path from `--scenario`.
    pub scenario_path: Option<PathBuf>,
    /// Inline scenario JSON from `--scenario-json`.
    pub scenario_json: Option<String>,
    /// Explicit stdin log file path from `--stdin-log`.
    pub stdin_log: Option<PathBuf>,
    /// Explicit launch log file path from `--launch-log`.
    pub launch_log: Option<PathBuf>,
    /// Exact raw command-line arguments passed to the process (excluding `argv[0]`).
    pub raw_args: Vec<String>,
    /// Values passed via `--append-system-prompt` in CLI order.
    pub append_system_prompt: Vec<String>,
    /// Values passed via `--append-system-prompt-file` in CLI order.
    pub append_system_prompt_files: Vec<String>,
    /// Value passed via `--system-prompt-snapshot`.
    pub system_prompt_snapshot: Option<String>,
    /// Value passed via `--stead-instructions` for Stead's pi extension.
    pub stead_instructions: Option<String>,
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
        let mut opts = Self {
            raw_args: args.clone(),
            ..Self::default()
        };
        let mut new_session_id: Option<String> = None;
        let mut resume_session_id: Option<String> = None;

        let mut i = 0;
        while i < args.len() {
            let arg = &args[i];
            if arg == "--version" || arg == "-v" {
                opts.show_version = true;
            } else if arg == "-p" || arg == "--print" {
                opts.print_mode = true;
            } else if arg == "--include-partial-messages" {
                opts.include_partial_messages = true;
            } else if arg == "--replay-user-messages" {
                opts.replay_user_messages = true;
            } else if arg == "--sign-in" {
                opts.sign_in = true;
            } else if arg == "--fork-session" {
                opts.fork_session = true;
            } else if let Some(val) = take_opt(&args, &mut i, "--resume-session-at")? {
                if val.is_empty() {
                    return Err(ConfigError::InvalidArgs(
                        "--resume-session-at requires a non-empty value".to_owned(),
                    ));
                }
                opts.resume_session_at = Some(val);
            } else if let Some(val) = take_opt(&args, &mut i, "--scenario")? {
                opts.scenario_path = Some(PathBuf::from(val));
            } else if let Some(val) = take_opt(&args, &mut i, "--scenario-json")? {
                opts.scenario_json = Some(val);
            } else if let Some(val) = take_opt(&args, &mut i, "--stdin-log")? {
                opts.stdin_log = Some(PathBuf::from(val));
            } else if let Some(val) = take_opt(&args, &mut i, "--launch-log")? {
                opts.launch_log = Some(PathBuf::from(val));
            } else if let Some(val) = take_opt(&args, &mut i, "--append-system-prompt")? {
                opts.append_system_prompt.push(val);
            } else if let Some(val) = take_opt(&args, &mut i, "--append-system-prompt-file")? {
                opts.append_system_prompt_files.push(val);
            } else if let Some(val) = take_opt(&args, &mut i, "--system-prompt-snapshot")? {
                opts.system_prompt_snapshot = Some(val);
            } else if let Some(val) = take_opt(&args, &mut i, "--stead-instructions")? {
                opts.stead_instructions = Some(val);
            } else if arg == "--" {
                let rest = &args[i + 1..];
                if !rest.is_empty() {
                    opts.prompt = Some(rest.join(" "));
                }
                break;
            } else if let Some(val) = take_opt(&args, &mut i, "--mode")? {
                if !matches!(val.as_str(), "rpc" | "json") {
                    return Err(ConfigError::InvalidArgs(format!(
                        "unsupported --mode {val:?} (expected \"rpc\" or \"json\")"
                    )));
                }
                opts.mode = Some(val);
            } else if let Some(val) = take_opt(&args, &mut i, "--fork")? {
                if val.is_empty() {
                    return Err(ConfigError::InvalidArgs(
                        "--fork requires a non-empty value".to_owned(),
                    ));
                }
                opts.fork_from = Some(val);
            } else if let Some(val) = take_opt(&args, &mut i, "--mcp-config")? {
                opts.mcp_configs.push(val);
            } else if let Some(val) = take_opt(&args, &mut i, "--stead-mcp")? {
                opts.stead_mcp = Some(val);
            } else if let Some(val) =
                take_opt_any(&args, &mut i, &["--allowedTools", "--allowed-tools"])?
            {
                opts.allowed_tools.extend(
                    val.split(',')
                        .map(str::trim)
                        .filter(|entry| !entry.is_empty())
                        .map(str::to_owned),
                );
            } else if let Some(val) =
                take_opt_any(&args, &mut i, &["--disallowedTools", "--disallowed-tools"])?
            {
                opts.disallowed_tools.extend(
                    val.split(',')
                        .map(str::trim)
                        .filter(|entry| !entry.is_empty())
                        .map(str::to_owned),
                );
            } else if let Some(val) = take_opt(&args, &mut i, "--model")? {
                opts.model = Some(val);
            } else if let Some(val) = take_opt(&args, &mut i, "--model-option")? {
                let set = val.split_once('=').and_then(|(id, value)| {
                    Some((id.to_owned(), serde_json::from_str(value).ok()?))
                });
                let Some((id, value)) = set else {
                    return Err(ConfigError::InvalidArgs(format!(
                        "--model-option takes <id>=<value as JSON>, not {val:?}"
                    )));
                };
                opts.model_options.insert(id, value);
            } else if let Some(val) = take_opt(&args, &mut i, "--session-id")? {
                if val.is_empty() {
                    return Err(ConfigError::InvalidArgs(
                        "--session-id requires a non-empty value".to_owned(),
                    ));
                }
                new_session_id = Some(val);
            } else if let Some(val) = take_opt_any(&args, &mut i, &["--resume", "-r", "--session"])?
            {
                if val.is_empty() {
                    return Err(ConfigError::InvalidArgs(
                        "--resume/--session requires a non-empty value".to_owned(),
                    ));
                }
                resume_session_id = Some(val);
            } else if let Some(val) = take_opt(&args, &mut i, "--output-format")? {
                if !matches!(val.as_str(), "stream-json" | "json") {
                    return Err(ConfigError::InvalidArgs(format!(
                        "unsupported --output-format {val:?} (expected \"stream-json\" or \"json\")"
                    )));
                }
                opts.output_format = Some(val);
            } else if let Some(val) = take_opt(&args, &mut i, "--input-format")? {
                if val != "stream-json" {
                    return Err(ConfigError::InvalidArgs(format!(
                        "unsupported --input-format {val:?} (expected \"stream-json\")"
                    )));
                }
            } else if is_known_harness_value_flag(arg) {
                if !arg.contains('=') {
                    if i + 1 >= args.len() {
                        return Err(ConfigError::InvalidArgs(format!(
                            "flag {arg} requires a value"
                        )));
                    }
                    i += 1;
                }
            } else if is_known_harness_bool_flag(arg) {
                // Accepted for drop-in compatibility when invoked as `claude` or `pi`.
            } else {
                return Err(ConfigError::InvalidArgs(format!("unknown flag {arg:?}")));
            }
            i += 1;
        }

        opts.session_flag = if opts.fork_session {
            if opts.fork_from.is_some() {
                return Err(ConfigError::InvalidArgs(
                    "--fork and --fork-session cannot be combined".to_owned(),
                ));
            }
            let Some(parent) = resume_session_id else {
                return Err(ConfigError::InvalidArgs(
                    "--fork-session requires --resume <parent>".to_owned(),
                ));
            };
            opts.fork_from = Some(parent);
            match new_session_id {
                Some(session_id) => SessionFlag::New { session_id },
                None => SessionFlag::Unspecified,
            }
        } else {
            match (new_session_id, resume_session_id, &opts.fork_from) {
                (Some(_), Some(_), _) => {
                    return Err(ConfigError::InvalidArgs(
                        "--session-id and --resume/--session cannot be combined".to_owned(),
                    ));
                }
                (_, Some(_), Some(_)) => {
                    return Err(ConfigError::InvalidArgs(
                        "--fork and --resume/--session cannot be combined".to_owned(),
                    ));
                }
                (Some(session_id), None, _) => SessionFlag::New { session_id },
                (None, Some(session_id), _) => SessionFlag::Resume { session_id },
                (None, None, _) => SessionFlag::Unspecified,
            }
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

    pub(crate) fn resolve_session(&self, scenario: &Scenario) -> ResolvedSession {
        match &self.session_flag {
            SessionFlag::New { session_id } => ResolvedSession {
                id: session_id.clone(),
                resumed: false,
            },
            SessionFlag::Resume { session_id } => ResolvedSession {
                id: session_id.clone(),
                resumed: true,
            },
            SessionFlag::Unspecified => ResolvedSession {
                id: scenario
                    .session_id
                    .clone()
                    .unwrap_or_else(|| DEFAULT_SESSION_ID.to_owned()),
                resumed: false,
            },
        }
    }

    pub(crate) fn resolve_stdin_log(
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

    /// Resolves the launch log file path from CLI flags, environment, or scenario.
    pub fn resolve_launch_log(
        &self,
        scenario: Option<&Scenario>,
        env: &BTreeMap<String, String>,
    ) -> Option<PathBuf> {
        if let Some(path) = &self.launch_log {
            return Some(path.clone());
        }
        if let Some(path) = env.get(ENV_LAUNCH_LOG)
            && !path.is_empty()
        {
            return Some(PathBuf::from(path));
        }
        scenario.and_then(|scenario| scenario.launch_log.clone())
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

fn take_opt_any(
    args: &[String],
    index: &mut usize,
    names: &[&str],
) -> Result<Option<String>, ConfigError> {
    for name in names {
        if let Some(val) = take_opt(args, index, name)? {
            return Ok(Some(val));
        }
    }
    Ok(None)
}

fn is_known_harness_bool_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--verbose"
            | "--bare"
            | "--safe-mode"
            | "--dangerously-skip-permissions"
            | "--allow-dangerously-skip-permissions"
            | "--prompt-suggestions"
            | "--no-session-persistence"
            | "--strict-mcp-config"
            | "--await-initialize"
            | "--disable-slash-commands"
            | "--forward-subagent-text"
            | "--no-chrome"
            | "--no-optional-locks"
            | "--no-session"
            | "--no-tools"
            | "--no-mcp"
            | "--no-skills"
            | "--no-prompt-templates"
            | "--no-context-files"
            | "--stead-fast"
            | "--approve"
            | "--no-approve"
            | "-c"
            | "--continue"
    )
}

fn is_known_harness_value_flag(arg: &str) -> bool {
    let flag = arg.split('=').next().unwrap_or(arg);
    matches!(
        flag,
        "--permission-mode"
            | "--permission-prompt-tool"
            | "--permission-prompts"
            | "--fallback-model"
            | "--effort"
            | "--thinking"
            | "--extension"
            | "--max-thinking-tokens"
            | "--thinking-display"
            | "--max-turns"
            | "--max-budget-usd"
            | "--setting-sources"
            | "--settings"
            | "--managed-settings"
            | "--system-prompt"
            | "--add-dir"
            | "--tools"
            | "--allowedTools"
            | "--allowed-tools"
            | "--disallowedTools"
            | "--disallowed-tools"
            | "--agent"
            | "--agents"
            | "--plugin-dir"
            | "--json-schema"
            | "--debug-file"
    )
}

#[cfg(test)]
mod tests {
    use super::{CliOptions, SessionFlag};

    #[test]
    fn resume_accepts_flag_like_value_without_eagerly_parsing_session_flag() {
        let parsed = CliOptions::parse(["--resume", "--session"]).expect("parse --resume value");
        assert_eq!(
            parsed.session_flag,
            SessionFlag::Resume {
                session_id: "--session".to_owned(),
            }
        );
    }

    #[test]
    fn accepts_resume_session_at_flag_with_resume() {
        let parsed = CliOptions::parse([
            "--resume",
            "00000000-0000-4000-8000-000000000001",
            "--resume-session-at",
            "00000000-0000-4000-8000-000000000002",
        ])
        .expect("parse --resume with --resume-session-at");
        assert_eq!(
            parsed.session_flag,
            SessionFlag::Resume {
                session_id: "00000000-0000-4000-8000-000000000001".to_owned(),
            }
        );
        assert_eq!(
            parsed.resume_session_at.as_deref(),
            Some("00000000-0000-4000-8000-000000000002")
        );
    }

    #[test]
    fn accepts_claude_fork_session_flags_with_session_id_and_cut() {
        let parsed = CliOptions::parse([
            "--resume",
            "00000000-0000-4000-8000-000000000001",
            "--fork-session",
            "--resume-session-at",
            "00000000-0000-4000-8000-000000000002",
            "--session-id",
            "00000000-0000-4000-8000-000000000003",
        ])
        .expect("parse claude fork flags");
        assert!(parsed.fork_session);
        assert_eq!(
            parsed.fork_from.as_deref(),
            Some("00000000-0000-4000-8000-000000000001")
        );
        assert_eq!(
            parsed.resume_session_at.as_deref(),
            Some("00000000-0000-4000-8000-000000000002")
        );
        assert_eq!(
            parsed.session_flag,
            SessionFlag::New {
                session_id: "00000000-0000-4000-8000-000000000003".to_owned(),
            }
        );
    }

    #[test]
    fn rejects_fork_session_without_resume() {
        assert!(CliOptions::parse(["--fork-session"]).is_err());
    }

    #[test]
    fn accepts_pi_project_trust_flags() {
        let approve = CliOptions::parse(["--mode", "rpc", "--approve"]).expect("parse --approve");
        assert!(approve.raw_args.iter().any(|arg| arg == "--approve"));
        let no_approve =
            CliOptions::parse(["--mode", "rpc", "--no-approve"]).expect("parse --no-approve");
        assert!(no_approve.raw_args.iter().any(|arg| arg == "--no-approve"));
    }
}
