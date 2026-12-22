//! Steady's build identity, which `steady --build` prints for upgrade checks.

use stead_protocol::handshake::Build;

/// This binary's build: the workspace version and the git commit it was built from.
pub fn current() -> Build {
    Build {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        git_sha: env!("STEAD_GIT_SHA").to_owned(),
    }
}

/// What `steady --build` prints: the build as one line of JSON, in the handshake's
/// [`Build`] shape, so an upgrade check can compare it with a client's build.
pub fn line() -> String {
    serde_json::to_string(&current()).expect("a Build always serializes")
}
