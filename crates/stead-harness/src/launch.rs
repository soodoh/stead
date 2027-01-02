//! Plain-data launch specifications (ADR 0014) for headless sessions, native Forks, sign-in
//! TUIs, one-shot text generation and probes.
//!
//! `stead-harness` never spawns processes. Adapters return a [`LaunchSpec`] describing the
//! binary, arguments, environment, working directory, and any files to write into the
//! Harness profile's home directory or Steady's state directory; Steady adds its own environment (such as holder socket
//! variables) and spawns the process through `stead-holder`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::adapter::LaunchSettings;
use crate::capabilities::{AccessLevel, Capabilities};
use crate::event::{Anchor, HarnessModel, NativeSessionId};
use crate::model_option::ModelOptionValue;
use crate::time::Timestamp;

/// How Antigravity signs in, matching `settings.json`'s `auth.type` / `modelProvider`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgyAuth {
    /// With a personal Google account (`oauth-personal`).
    Personal,
    /// With a business account.
    Business,
    /// With a Gemini API key (`gemini-api-key` and `modelProvider: "gemini"`).
    ApiKey,
    /// Through Google Cloud's Agent Platform / Vertex AI (`agent-platform`).
    AgentPlatform,
}

/// What a Harness profile sets for everything it launches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchProfile {
    /// Optional binary path override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<PathBuf>,
    /// Extra CLI arguments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
    /// Environment variables.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Profile home directory, when isolated from the user's default home.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_dir: Option<PathBuf>,
    /// The API key, for a Harness whose adapter wires it into launch settings or its environment
    /// (Antigravity sets `GEMINI_API_KEY` and `modelProvider: "gemini"`). Other adapters ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Antigravity authentication method, written to `<data-dir>/settings.json`
    /// (`antigravity-cli/settings.json` by default, or the `--app-data-dir` directory for
    /// `agy acp`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<AgyAuth>,
    /// Google Cloud project id for Antigravity Agent Platform auth (`gcp.project`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gcp_project: Option<String>,
    /// Google Cloud location for Antigravity Agent Platform auth (`gcp.location`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gcp_location: Option<String>,
}

/// Stdio MCP server configuration Stead injects into a Harness session alongside the profile's
/// own MCP servers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerSpec {
    /// MCP server name (for example `"stead"`).
    pub name: String,
    /// Absolute path to the executable (for example `steady`).
    pub command: PathBuf,
    /// Command-line arguments passed to `command` (for example `["mcp"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Extra environment variables for the MCP server process.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Unprefixed tool names on this server that Stead pre-approves by name (never a wildcard).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_approved_tools: Vec<String>,
}

/// Whether a headless launch starts a new Harness session, resumes an existing one or forks one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HeadlessSession {
    /// Start a brand-new Harness session.
    New {
        /// Optional caller-chosen session id for harnesses that accept one upfront (such as
        /// Claude Code's `--session-id`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<NativeSessionId>,
    },
    /// Resume an existing Harness session by its native session id.
    Resume {
        /// Native session id to resume.
        session_id: NativeSessionId,
    },
    /// Fork an existing Harness session natively into a new one.
    Fork {
        /// Native session id of the session to fork.
        parent_session_id: NativeSessionId,
        /// The last item of the parent that the new session keeps, or `None` to keep them all.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<Anchor>,
        /// Optional caller-chosen id of the new session, for harnesses that accept one upfront.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<NativeSessionId>,
    },
}

impl HeadlessSession {
    /// The id of the session that the launch opens, unless the Harness is to choose it.
    pub fn session_id(&self) -> Option<&NativeSessionId> {
        match self {
            Self::New { session_id } | Self::Fork { session_id, .. } => session_id.as_ref(),
            Self::Resume { session_id } => Some(session_id),
        }
    }
}

/// Inputs Steady provides when asking an adapter for a headless [`LaunchSpec`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadlessLaunchRequest {
    /// Working directory for the Harness process.
    pub cwd: PathBuf,
    /// Whether to start a new session, resume an existing one or fork one.
    pub session: HeadlessSession,
    /// What the Harness may do without asking when it starts. An adapter refuses a level that
    /// its static capabilities don't have, with
    /// [`check_access_level`](Self::check_access_level).
    pub access_level: AccessLevel,
    /// The Harness's name for the model, or `None` for the one it uses by itself. An adapter
    /// refuses one unless its [launch settings](crate::adapter::Adapter::launch_settings) have it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The Harness's name for the effort level, as for the `model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The values of the [model options](crate::model_option) that were chosen, by the options'
    /// ids, as for the `model`. A speed that wasn't chosen is here too, at
    /// [standard](crate::model_option::ModelOption::standard), so that the Harness doesn't start with
    /// a faster one by itself. The current model may not have it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_options: BTreeMap<String, ModelOptionValue>,
    /// Steady's state directory, where a Harness that needs files of Stead's own gets them, or
    /// `None` when the caller has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<PathBuf>,
    /// Optional stdio MCP server Stead injects alongside the profile's own MCP servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_server: Option<McpServerSpec>,
    /// Stead's fixed instructions text to add to the Harness's own prompt, when enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Whether the owner trusts project-level Harness configuration files in `cwd`. Adapters that
    /// support a project-trust launch override (such as pi's `--approve` and `--no-approve`) apply
    /// it; `None` leaves project trust unset, and other adapters ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_trust: Option<bool>,
    /// What the Harness profile sets.
    #[serde(flatten)]
    pub profile: LaunchProfile,
}

/// Every new request asks for full access, the one level every Harness has.
/// [`with_access_level`](Self::with_access_level) asks for another.
impl HeadlessLaunchRequest {
    /// Creates a request to start a new headless Harness session in `cwd`.
    pub fn new_session(cwd: impl Into<PathBuf>) -> Self {
        Self::for_session(cwd, HeadlessSession::New { session_id: None })
    }

    /// Creates a request to resume an existing headless Harness session in `cwd`.
    pub fn resume(cwd: impl Into<PathBuf>, session_id: NativeSessionId) -> Self {
        Self::for_session(cwd, HeadlessSession::Resume { session_id })
    }

    /// Creates a request to fork a Harness session in `cwd`, keeping its items up to and
    /// including the one `at` the anchor, or all of them.
    pub fn fork(
        cwd: impl Into<PathBuf>,
        parent_session_id: NativeSessionId,
        at: Option<Anchor>,
    ) -> Self {
        let session = HeadlessSession::Fork {
            parent_session_id,
            at,
            session_id: None,
        };
        Self::for_session(cwd, session)
    }

    fn for_session(cwd: impl Into<PathBuf>, session: HeadlessSession) -> Self {
        Self {
            cwd: cwd.into(),
            session,
            access_level: AccessLevel::FullAccess,
            model: None,
            effort: None,
            model_options: BTreeMap::new(),
            state_dir: None,
            mcp_server: None,
            instructions: None,
            project_trust: None,
            profile: LaunchProfile::default(),
        }
    }

    /// Sets what the Harness may do without asking when it starts.
    #[must_use]
    pub fn with_access_level(mut self, access_level: AccessLevel) -> Self {
        self.access_level = access_level;
        self
    }

    /// Sets an upfront session id when starting a new session or forking one.
    #[must_use]
    pub fn with_session_id(mut self, session_id: NativeSessionId) -> Self {
        match &mut self.session {
            HeadlessSession::New { session_id: slot }
            | HeadlessSession::Fork {
                session_id: slot, ..
            } => *slot = Some(session_id),
            HeadlessSession::Resume { .. } => {}
        }
        self
    }

    /// Overrides the Harness executable path or binary name.
    #[must_use]
    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.profile.binary = Some(binary.into());
        self
    }

    /// Sets Steady's state directory.
    #[must_use]
    pub fn with_state_dir(mut self, state_dir: impl Into<PathBuf>) -> Self {
        self.state_dir = Some(state_dir.into());
        self
    }

    /// Sets the profile home directory.
    #[must_use]
    pub fn with_home_dir(mut self, home_dir: impl Into<PathBuf>) -> Self {
        self.profile.home_dir = Some(home_dir.into());
        self
    }

    /// Sets a stdio MCP server to inject alongside the profile's own MCP servers.
    #[must_use]
    pub fn with_mcp_server(mut self, mcp_server: McpServerSpec) -> Self {
        self.mcp_server = Some(mcp_server);
        self
    }

    /// Sets Stead's instructions text to add to the Harness's own prompt.
    #[must_use]
    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = Some(instructions.into());
        self
    }

    /// Sets whether the owner trusts project-level Harness configuration files in `cwd`.
    #[must_use]
    pub fn with_project_trust(mut self, trusted: bool) -> Self {
        self.project_trust = Some(trusted);
        self
    }

    /// Refuses an access level that isn't among an adapter's static `capabilities`. A Harness
    /// launched anyway would do more than the caller allowed.
    pub fn check_access_level(&self, capabilities: &Capabilities) -> Result<(), LaunchError> {
        let level = self.access_level;
        if capabilities.supports(level.capability()) {
            return Ok(());
        }
        Err(LaunchError::Unsupported(format!("{level:?} access")))
    }

    /// Refuses a model, an effort or a model option that isn't among an adapter's launch `settings`.
    /// A Harness launched anyway would use another.
    pub fn check_settings(&self, settings: LaunchSettings) -> Result<(), LaunchError> {
        let refused = [
            (self.model.is_some() && !settings.model, "a model"),
            (self.effort.is_some() && !settings.effort, "an effort"),
            (
                !self.model_options.is_empty() && !settings.model_options,
                "a model option",
            ),
        ];
        match refused.into_iter().find(|(is_refused, _)| *is_refused) {
            Some((_, what)) => Err(LaunchError::Unsupported(format!("{what} at launch"))),
            None => Ok(()),
        }
    }
}

/// Inputs for a [`LaunchSpec`] that opens the Harness's own TUI in a sign-in Terminal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignInLaunchRequest {
    /// Working directory for the Harness process.
    pub cwd: PathBuf,
    /// What the Harness profile sets.
    #[serde(flatten)]
    pub profile: LaunchProfile,
}

/// Inputs for a [`LaunchSpec`] that generates one text, prints it and exits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OneShotLaunchRequest {
    /// Working directory for the Harness process.
    pub cwd: PathBuf,
    /// The Harness's name for the model to use.
    pub model: String,
    /// What to ask the model.
    pub prompt: String,
    /// Steady's state directory, where a Harness that needs files of Stead's own gets them, or
    /// `None` when the caller has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<PathBuf>,
    /// What the Harness profile sets.
    #[serde(flatten)]
    pub profile: LaunchProfile,
}

/// Inputs for a [`LaunchSpec`] that asks the Harness about itself, prints the answer and exits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeLaunchRequest {
    /// Working directory for the Harness process.
    pub cwd: PathBuf,
    /// What to ask.
    pub probe: ProbeKind,
    /// What the Harness profile sets.
    #[serde(flatten)]
    pub profile: LaunchProfile,
}

/// What a probe asks a Harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ProbeKind {
    /// Its version, as `pi --version` does.
    Version,
    /// How much of the account's quota is used, as `agy usage` does.
    Usage,
    /// Which models and effort levels the Harness offers.
    Models,
}

/// What a probe found out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ProbeReport {
    /// The answer to [`ProbeKind::Version`].
    Version {
        /// The Harness version.
        version: String,
    },
    /// The answer to [`ProbeKind::Usage`].
    Usage {
        /// Every quota the Harness reports.
        windows: Vec<UsageWindow>,
    },
    /// The answer to [`ProbeKind::Models`].
    Models {
        /// Every model the Harness reports, in its own order.
        models: Vec<HarnessModel>,
        /// The Harness's default model id, if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default_model: Option<String>,
    },
}

/// One quota of an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageWindow {
    /// The Harness's name for the quota.
    pub name: String,
    /// How much of it is used, in percent.
    pub used_percent: u8,
    /// When it resets, if the Harness says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<Timestamp>,
}

/// A file an adapter asks Steady to write into the Harness profile's home directory before
/// spawning the Harness process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomeFile {
    /// Path relative to the Harness profile's home directory.
    pub relative_path: PathBuf,
    /// Exact bytes to write.
    pub contents: Vec<u8>,
    /// Optional Unix permission bits (for example `0o600` for credential-bearing files).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
}

impl HomeFile {
    /// Creates a home file from raw bytes.
    pub fn bytes(relative_path: impl Into<PathBuf>, contents: impl Into<Vec<u8>>) -> Self {
        Self {
            relative_path: relative_path.into(),
            contents: contents.into(),
            mode: None,
        }
    }

    /// Creates a home file from UTF-8 text.
    pub fn utf8(relative_path: impl Into<PathBuf>, contents: impl Into<String>) -> Self {
        Self::bytes(relative_path, contents.into().into_bytes())
    }

    /// Sets Unix file permission bits to apply when writing this file.
    #[must_use]
    pub fn with_mode(mut self, mode: u32) -> Self {
        self.mode = Some(mode);
        self
    }
}

/// A file of Stead's own that an adapter asks Steady to write into its state directory before
/// spawning the Harness process, such as an extension the arguments name.
///
/// Every launch asks for its files again, and a running process may still read the ones before,
/// so Steady has to replace a file as one step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateFile {
    /// Path relative to the `state_dir` of the launch request.
    pub relative_path: PathBuf,
    /// Exact text to write.
    pub contents: String,
}

/// Plain-data specification of a Harness process to launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchSpec {
    /// Executable name or path to invoke.
    pub binary: PathBuf,
    /// Command-line arguments passed to `binary`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment variables to set on the process, in deterministic key order.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Working directory for the process.
    pub cwd: PathBuf,
    /// Files to write into the profile's home directory prior to spawning.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub home_files: Vec<HomeFile>,
    /// Files to write into Steady's state directory prior to spawning.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub state_files: Vec<StateFile>,
}

impl LaunchSpec {
    /// Creates a minimal launch spec with the given executable and working directory.
    pub fn new(binary: impl Into<PathBuf>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: cwd.into(),
            home_files: Vec::new(),
            state_files: Vec::new(),
        }
    }
}

/// Error returned when an adapter cannot construct a [`LaunchSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LaunchError {
    /// The adapter requires an explicit binary path and none was supplied in the request.
    MissingBinary,
    /// One or more fields of the launch request are invalid for this adapter.
    InvalidRequest(String),
    /// The adapter does not support the requested launch mode (for example resuming).
    Unsupported(String),
}

impl fmt::Display for LaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingBinary => f.write_str("launch request must specify a harness binary"),
            Self::InvalidRequest(reason) => write!(f, "invalid launch request: {reason}"),
            Self::Unsupported(reason) => write!(f, "unsupported launch mode: {reason}"),
        }
    }
}

impl std::error::Error for LaunchError {}

/// Error returned when an adapter can't make sense of what a one-shot or probe printed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum OutputError {
    /// The adapter has no such launch, so it can't parse its output either.
    Unsupported(String),
    /// The output isn't in the expected format.
    Malformed(String),
    /// The Harness printed an error instead of an answer.
    Failed(String),
}

impl fmt::Display for OutputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(what) => write!(f, "unsupported harness output: {what}"),
            Self::Malformed(reason) => write!(f, "malformed harness output: {reason}"),
            Self::Failed(error) => write!(f, "the harness reported an error: {error}"),
        }
    }
}

impl std::error::Error for OutputError {}
