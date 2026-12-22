//! This `stead` binary's build identity, sent in every protocol `hello`.

use stead_protocol::handshake::Build;

/// This binary's build: the workspace version and the git commit it was built from.
pub fn current() -> Build {
    Build {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        git_sha: env!("STEAD_GIT_SHA").to_owned(),
    }
}
