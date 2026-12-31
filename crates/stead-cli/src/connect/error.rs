//! Connection errors, handshake rejection formatting, and exit-code mapping.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use stead_protocol::handshake::{Build, RejectReason, Upgrade};

use super::EnvironmentName;
use crate::cli::ExitStatus;

/// Why connecting to Steady failed.
#[derive(Debug)]
pub enum ConnectError {
    /// The requested Environment has no active connection.
    NotConfigured {
        /// The Environment that was queried.
        environment: EnvironmentName,
    },
    /// Steady was unreachable and auto-start was disabled, or a non-retryable I/O error
    /// occurred while dialing the socket.
    Unreachable {
        /// The socket path tried.
        socket_path: PathBuf,
        /// The underlying OS error.
        source: io::Error,
    },
    /// Spawning `steady start` failed.
    StartSpawnFailed {
        /// The `steady` binary path tried.
        steady_path: PathBuf,
        /// The socket path being connected to.
        socket_path: PathBuf,
        /// The underlying OS error.
        source: io::Error,
    },
    /// `steady start` exited with an error status (neither 0 nor 75).
    StartFailed {
        /// The `steady` binary path tried.
        steady_path: PathBuf,
        /// The socket path being connected to.
        socket_path: PathBuf,
        /// Process exit code, or `None` if terminated by a signal.
        status_code: Option<i32>,
        /// Captured standard error from `steady start`.
        stderr: String,
    },
    /// `steady start` returned success/already-running, but the socket did not accept
    /// within the retry timeout.
    StartTimedOut {
        /// The `steady` binary path tried.
        steady_path: PathBuf,
        /// The socket path tried.
        socket_path: PathBuf,
        /// How long connection retries ran.
        timeout: Duration,
        /// Captured standard error from `steady start`.
        stderr: String,
        /// The last socket connect error observed.
        last_error: io::Error,
    },
    /// Steady refused the client during the protocol handshake.
    Rejected {
        /// The Environment that rejected the client.
        environment: EnvironmentName,
        /// The rejection reason sent by Steady.
        reason: Box<RejectReason>,
        /// This `stead` binary's build identity.
        client_build: Box<Build>,
    },
    /// The socket connected, but the protocol handshake did not finish within the timeout.
    HandshakeTimedOut {
        /// The Environment being connected to.
        environment: EnvironmentName,
        /// The socket path tried.
        socket_path: PathBuf,
        /// How long the client waited for `welcome`.
        timeout: Duration,
    },
}

impl ConnectError {
    /// Maps this error to the frozen CLI exit-code contract.
    pub fn exit_status(&self) -> ExitStatus {
        match self {
            Self::NotConfigured { .. } => ExitStatus::UsageOrRequestError,
            Self::Unreachable { .. }
            | Self::StartSpawnFailed { .. }
            | Self::StartFailed { .. }
            | Self::StartTimedOut { .. }
            | Self::HandshakeTimedOut { .. } => ExitStatus::SteadyUnreachable,
            Self::Rejected { reason, .. } => rejection_exit_status(reason),
        }
    }
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured { environment } => {
                write!(f, "environment '{environment}' is not configured")
            }
            Self::Unreachable {
                socket_path,
                source,
            } => write!(
                f,
                "Steady isn't running at {}: {source}",
                socket_path.display()
            ),
            Self::StartSpawnFailed {
                steady_path,
                socket_path,
                source,
            } => write!(
                f,
                "failed to start Steady using {} (for {}): {source}",
                steady_path.display(),
                socket_path.display()
            ),
            Self::StartFailed {
                steady_path,
                socket_path,
                status_code,
                stderr,
            } => {
                let status = status_code.map_or_else(
                    || "terminated by signal".to_owned(),
                    |code| format!("exit status {code}"),
                );
                let stderr = stderr.trim();
                if stderr.is_empty() {
                    write!(
                        f,
                        "failed to start Steady using {} ({status}) for {}",
                        steady_path.display(),
                        socket_path.display()
                    )
                } else {
                    write!(
                        f,
                        "failed to start Steady using {} ({status}) for {}: {stderr}",
                        steady_path.display(),
                        socket_path.display()
                    )
                }
            }
            Self::StartTimedOut {
                steady_path,
                socket_path,
                timeout,
                stderr,
                last_error,
            } => {
                let stderr = stderr.trim();
                if stderr.is_empty() {
                    write!(
                        f,
                        "failed to connect to Steady at {} after starting {} within {:.1}s: {last_error}",
                        socket_path.display(),
                        steady_path.display(),
                        timeout.as_secs_f64()
                    )
                } else {
                    write!(
                        f,
                        "failed to connect to Steady at {} after starting {} within {:.1}s: {last_error} (steady stderr: {stderr})",
                        socket_path.display(),
                        steady_path.display(),
                        timeout.as_secs_f64()
                    )
                }
            }
            Self::Rejected {
                environment,
                reason,
                client_build,
            } => f.write_str(&format_rejection(reason, client_build, environment)),
            Self::HandshakeTimedOut {
                environment,
                socket_path,
                timeout,
            } => write!(
                f,
                "timed out waiting for handshake from {environment} Steady at {} after {:.1}s",
                socket_path.display(),
                timeout.as_secs_f64()
            ),
        }
    }
}

impl std::error::Error for ConnectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unreachable { source, .. } | Self::StartSpawnFailed { source, .. } => {
                Some(source)
            }
            Self::StartTimedOut { last_error, .. } => Some(last_error),
            Self::NotConfigured { .. }
            | Self::StartFailed { .. }
            | Self::Rejected { .. }
            | Self::HandshakeTimedOut { .. } => None,
        }
    }
}

/// Formats a [`Build`] for user-facing version mismatch messages.
pub fn format_build(build: &Build) -> String {
    let short_sha: String = build.git_sha.chars().take(8).collect();
    if short_sha.is_empty() {
        build.version.clone()
    } else {
        format!("{} ({short_sha})", build.version)
    }
}

/// Maps a protocol handshake [`RejectReason`] to the frozen CLI exit-code contract.
pub const fn rejection_exit_status(reason: &RejectReason) -> ExitStatus {
    match reason {
        RejectReason::BuildMismatch { .. } | RejectReason::MajorMismatch => {
            ExitStatus::VersionMismatch
        }
        RejectReason::AuthFailed
        | RejectReason::DeviceRevoked
        | RejectReason::PairingCodeInvalid
        | RejectReason::LocalAuthNotAllowed => ExitStatus::UsageOrRequestError,
    }
}

/// Formats a protocol handshake [`RejectReason`] for display to the user.
pub fn format_rejection(
    reason: &RejectReason,
    client_build: &Build,
    environment: &EnvironmentName,
) -> String {
    match reason {
        RejectReason::BuildMismatch {
            server_build,
            upgrade,
        } => {
            let server = format_build(server_build);
            let client = format_build(client_build);
            match upgrade {
                Upgrade::Client => {
                    format!("upgrade stead: Steady runs {server}, this stead is {client}")
                }
                Upgrade::Server => {
                    format!("upgrade Steady: Steady runs {server}, this stead is {client}")
                }
                Upgrade::Either if environment.is_local() => format!(
                    "build mismatch: Steady runs {server}, this stead is {client}; run `stead steady restart` to switch Steady to this build"
                ),
                Upgrade::Either => format!(
                    "build mismatch: Steady runs {server}, this stead is {client}; upgrade either side so both run the same build"
                ),
            }
        }
        RejectReason::MajorMismatch => {
            "protocol major version mismatch between stead and Steady; upgrade stead or Steady"
                .to_owned()
        }
        RejectReason::AuthFailed => "authentication failed when connecting to Steady".to_owned(),
        RejectReason::DeviceRevoked => {
            "this Device has been revoked by Steady; pair it again to reconnect".to_owned()
        }
        RejectReason::PairingCodeInvalid => {
            "this pairing code can't be used: it has expired, was used or revoked, or isn't one of \
             this Environment's; mint a new one"
                .to_owned()
        }
        RejectReason::LocalAuthNotAllowed => {
            "local authentication is not allowed on this Route".to_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_mismatch_formats_and_exit_codes_follow_spec() {
        let client = Build {
            version: "0.1.0".to_owned(),
            git_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
        };
        let newer_steady = Build {
            version: "0.2.0".to_owned(),
            git_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
        };
        let same_ver_diff_sha = Build {
            version: "0.1.0".to_owned(),
            git_sha: "cccccccccccccccccccccccccccccccccccccccc".to_owned(),
        };

        let upgrade_client = RejectReason::BuildMismatch {
            server_build: newer_steady,
            upgrade: Upgrade::Client,
        };
        assert_eq!(
            rejection_exit_status(&upgrade_client),
            ExitStatus::VersionMismatch
        );
        assert_eq!(
            format_rejection(&upgrade_client, &client, &EnvironmentName::Local),
            "upgrade stead: Steady runs 0.2.0 (bbbbbbbb), this stead is 0.1.0 (aaaaaaaa)"
        );

        let same_version = RejectReason::BuildMismatch {
            server_build: same_ver_diff_sha,
            upgrade: Upgrade::Either,
        };
        assert_eq!(
            rejection_exit_status(&same_version),
            ExitStatus::VersionMismatch
        );
        let msg = format_rejection(&same_version, &client, &EnvironmentName::Local);
        assert!(msg.contains("stead steady restart"), "{msg}");
        assert!(msg.contains("0.1.0 (cccccccc)"), "{msg}");
        assert!(msg.contains("0.1.0 (aaaaaaaa)"), "{msg}");

        let remote_same = format_rejection(
            &same_version,
            &client,
            &EnvironmentName::Named("vps".to_owned()),
        );
        assert!(
            !remote_same.contains("stead steady restart"),
            "{remote_same}"
        );
        assert!(remote_same.contains("upgrade either side"), "{remote_same}");

        assert_eq!(
            rejection_exit_status(&RejectReason::MajorMismatch),
            ExitStatus::VersionMismatch
        );
        assert_eq!(
            rejection_exit_status(&RejectReason::AuthFailed),
            ExitStatus::UsageOrRequestError
        );
        assert_eq!(
            rejection_exit_status(&RejectReason::DeviceRevoked),
            ExitStatus::UsageOrRequestError
        );
        let revoked_msg = format_rejection(
            &RejectReason::DeviceRevoked,
            &client,
            &EnvironmentName::Named("vps".to_owned()),
        );
        assert!(revoked_msg.contains("revoked"), "{revoked_msg}");
        assert_eq!(
            rejection_exit_status(&RejectReason::PairingCodeInvalid),
            ExitStatus::UsageOrRequestError
        );
        let code_msg = format_rejection(
            &RejectReason::PairingCodeInvalid,
            &client,
            &EnvironmentName::Named("vps".to_owned()),
        );
        assert!(code_msg.contains("mint a new one"), "{code_msg}");
        assert_eq!(
            rejection_exit_status(&RejectReason::LocalAuthNotAllowed),
            ExitStatus::UsageOrRequestError
        );
    }
}
