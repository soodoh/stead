//! Plain-data launch specifications for headless Harness sessions (ADR 0014).
//!
//! `stead-harness` never spawns processes. Adapters return a [`LaunchSpec`] describing the
//! binary, arguments, environment, working directory, and any files to write into the
//! Harness profile's home directory; Steady adds its own environment (such as holder socket
//! variables) and spawns the process through `stead-holder`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::event::NativeSessionId;

/// Whether a headless launch starts a new Harness session or resumes an existing one.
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
}

/// Inputs Steady provides when asking an adapter for a headless [`LaunchSpec`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadlessLaunchRequest {
    /// Working directory for the Harness process.
    pub cwd: PathBuf,
    /// Whether to start a new session or resume an existing one.
    pub session: HeadlessSession,
    /// Optional binary path override from the Harness profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<PathBuf>,
    /// Extra CLI arguments configured on the Harness profile.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
    /// Environment variables configured on the Harness profile.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Profile home directory, when isolated from the user's default home.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_dir: Option<PathBuf>,
}

impl HeadlessLaunchRequest {
    /// Creates a request to start a new headless Harness session in `cwd`.
    pub fn new_session(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            session: HeadlessSession::New { session_id: None },
            binary: None,
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            home_dir: None,
        }
    }

    /// Creates a request to resume an existing headless Harness session in `cwd`.
    pub fn resume(cwd: impl Into<PathBuf>, session_id: NativeSessionId) -> Self {
        Self {
            cwd: cwd.into(),
            session: HeadlessSession::Resume { session_id },
            binary: None,
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            home_dir: None,
        }
    }

    /// Sets an upfront session id when starting a new session.
    #[must_use]
    pub fn with_session_id(mut self, session_id: NativeSessionId) -> Self {
        if let HeadlessSession::New { session_id: slot } = &mut self.session {
            *slot = Some(session_id);
        }
        self
    }

    /// Overrides the Harness executable path or binary name.
    #[must_use]
    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.binary = Some(binary.into());
        self
    }

    /// Sets the profile home directory.
    #[must_use]
    pub fn with_home_dir(mut self, home_dir: impl Into<PathBuf>) -> Self {
        self.home_dir = Some(home_dir.into());
        self
    }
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
