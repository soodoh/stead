//! Embeds the git commit `stead` is built from as `STEAD_GIT_SHA`, for the protocol
//! handshake's build identity.
//!
//! `STEAD_GIT_SHA` in the build's environment wins, for builds outside a git checkout.
//! Otherwise it's `git rev-parse HEAD`, or `unknown` when git can't say.

use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=STEAD_GIT_SHA");
    let sha = match std::env::var("STEAD_GIT_SHA") {
        Ok(sha) if !sha.is_empty() => sha,
        _ => {
            rerun_when_head_moves();
            git(&["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".to_owned())
        }
    };
    println!("cargo:rustc-env=STEAD_GIT_SHA={sha}");
}

/// Asks cargo to rerun this script when HEAD, any branch or the packed refs change. It
/// watches the whole `refs/heads` directory, because a branch that is only in
/// `packed-refs` gets a loose ref file on its next commit.
fn rerun_when_head_moves() {
    for file in ["HEAD", "packed-refs", "refs/heads"] {
        if let Some(path) = git(&["rev-parse", "--git-path", file])
            && Path::new(&path).exists()
        {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}
