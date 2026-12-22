//! Which clients Steady upgrades itself for, and into what.

use std::path::{Path, PathBuf};

use stead_protocol::handshake::{Build, Upgrade};
use stead_protocol::server::BuildMismatchDecision;

/// Whether `client`'s version is strictly higher than `own`, so that Steady is the side to
/// upgrade. Nothing else makes a build newer.
pub fn is_newer(client: &Build, own: &Build) -> bool {
    Upgrade::between(client, own) == Upgrade::Server
}

/// Decides what a Steady of build `own` does about a local client of build `client`, whose
/// `steady` says it is of build `target`. It re-execs only into the client's exact build,
/// and only when that is newer than its own.
pub fn decide(client: &Build, own: &Build, target: &Build) -> BuildMismatchDecision {
    if target == client && is_newer(client, own) {
        BuildMismatchDecision::ReExec
    } else {
        BuildMismatchDecision::Refuse
    }
}

/// The `steady` that belongs to a client whose executable is `peer`: the peer itself when it
/// is a `steady`, which is what a bridge is, and otherwise the one next to it.
pub fn target(peer: &Path) -> PathBuf {
    if peer.file_name().is_some_and(|name| name == "steady") {
        peer.to_owned()
    } else {
        peer.with_file_name("steady")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use BuildMismatchDecision::{ReExec, Refuse};

    fn build(version: &str, git_sha: &str) -> Build {
        Build {
            version: version.to_owned(),
            git_sha: git_sha.to_owned(),
        }
    }

    #[test]
    fn a_strictly_newer_client_whose_steady_matches_it_upgrades_steady() {
        for (own, client) in [
            ("0.1.0", "0.1.1"),
            ("0.9.0", "0.10.0"),
            ("0.2.0-rc.1", "0.2.0"),
            ("0.2.0-rc.2", "0.2.0-rc.10"),
        ] {
            let (own, client) = (build(own, "a"), build(client, "b"));
            assert_eq!(decide(&client, &own, &client), ReExec, "{own:?} {client:?}");
        }
    }

    #[test]
    fn an_older_client_is_refused() {
        for (own, client) in [
            ("0.1.1", "0.1.0"),
            ("0.10.0", "0.9.0"),
            ("0.2.0", "0.2.0-rc.1"),
        ] {
            let (own, client) = (build(own, "a"), build(client, "b"));
            assert_eq!(decide(&client, &own, &client), Refuse, "{own:?} {client:?}");
        }
    }

    #[test]
    fn a_client_of_the_same_version_but_another_build_is_refused() {
        for (own, client) in [("0.1.0", "0.1.0"), ("0.1.0", "0.1.0+later")] {
            let (own, client) = (build(own, "a"), build(client, "b"));
            assert_eq!(decide(&client, &own, &client), Refuse, "{own:?} {client:?}");
        }
    }

    #[test]
    fn a_client_whose_version_cannot_be_ordered_is_refused() {
        let (own, client) = (build("0.1.0", "a"), build("nightly", "b"));
        assert_eq!(decide(&client, &own, &client), Refuse);
    }

    #[test]
    fn a_newer_client_whose_steady_is_of_another_build_is_refused() {
        let (own, client) = (build("0.1.0", "a"), build("0.2.0", "b"));
        for target in [
            // The same version from another commit, a newer one still, and Steady's own.
            build("0.2.0", "c"),
            build("0.3.0", "b"),
            own.clone(),
        ] {
            assert_eq!(decide(&client, &own, &target), Refuse, "{target:?}");
        }
    }

    #[test]
    fn the_target_is_the_bridge_itself_or_the_steady_next_to_stead() {
        for (peer, steady) in [
            ("/new/bin/steady", "/new/bin/steady"),
            ("/new/bin/stead", "/new/bin/steady"),
            // How Linux names the executable of a process whose file was replaced.
            ("/new/bin/steady (deleted)", "/new/bin/steady"),
        ] {
            assert_eq!(target(Path::new(peer)), Path::new(steady));
        }
    }
}
