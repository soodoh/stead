//! Embeds the git commit Steady is built from as `STEAD_GIT_SHA`, for `steady --build`.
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

/// Asks cargo to rerun this script when HEAD, the branch it points at, or the packed refs
/// change.
fn rerun_when_head_moves() {
    let mut files = vec!["HEAD".to_owned(), "packed-refs".to_owned()];
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
        files.push(branch);
    }
    for file in files {
        if let Some(path) = git(&["rev-parse", "--git-path", &file])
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
