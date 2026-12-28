//! Embeds the git commit Steady is built from as `STEAD_GIT_SHA`, for `steady --build`, and the
//! web UI's files.
//!
//! `STEAD_GIT_SHA` in the build's environment wins, for builds outside a git checkout.
//! Otherwise it's `git rev-parse HEAD`, or `unknown` when git can't say.
//!
//! The web UI is what `bun run build:web` left in `packages/web/dist`. This never runs bun itself
//! (ADR 0016): where there is no such build, a page that says so takes its place.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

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
    embed_web_ui();
}

/// Writes `web_ui.rs`: an array of each web UI file's path, with `/` between its parts, and bytes.
fn embed_web_ui() {
    let variable = |name| PathBuf::from(env::var_os(name).expect("cargo sets it"));
    let manifest = variable("CARGO_MANIFEST_DIR");
    let web = manifest.join("../../packages/web");
    let dist = web.join("dist");
    let mut files = Vec::new();
    if dist.join("index.html").is_file() {
        println!("cargo:rerun-if-changed={}", dist.display());
        collect(&dist, "", &mut files);
        files.sort();
    } else {
        // Not `dist`: cargo would run this every time while a path that it watches is missing.
        println!("cargo:rerun-if-changed={}", web.display());
        let placeholder = manifest.join("src/web/placeholder.html");
        files.push(("index.html".to_owned(), placeholder));
    }
    let entries: String = files
        .iter()
        .map(|(name, path)| {
            let path = path.to_str().expect("a UTF-8 path");
            format!("    ({name:?}, include_bytes!({path:?}) as &[u8]),\n")
        })
        .collect();
    let out = variable("OUT_DIR").join("web_ui.rs");
    fs::write(out, format!("&[\n{entries}]\n")).expect("OUT_DIR takes files");
}

fn collect(dir: &Path, prefix: &str, files: &mut Vec<(String, PathBuf)>) {
    for entry in fs::read_dir(dir).expect("the web UI's build is readable") {
        let entry = entry.expect("the web UI's build is readable");
        let name = entry.file_name().into_string().expect("a UTF-8 name");
        let name = format!("{prefix}{name}");
        if entry.path().is_dir() {
            collect(&entry.path(), &format!("{name}/"), files);
        } else {
            files.push((name, entry.path()));
        }
    }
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
