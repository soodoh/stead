//! The web UI's files: the ones that are built into Steady, or the ones in `web.dir`.
//!
//! A file under `assets/` has a hash of its content in its name, which is how `packages/web` is
//! built. A browser may keep such a file for good, and has to ask again for every other one.

use std::borrow::Cow;
use std::fs;
use std::path::Path;

/// Each file of `packages/web/dist` by its path there, or a placeholder page as `index.html` where
/// Steady was built without it. `build.rs` writes it.
const BUILT_IN: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/web_ui.rs"));

/// The page that every path that is no file gets, so that the app can route it.
const INDEX: &str = "index.html";

/// A file of the web UI, and how it is to be served.
pub(super) struct Asset {
    pub content_type: &'static str,
    pub cache_control: &'static str,
    pub bytes: Cow<'static, [u8]>,
}

/// What a `GET` of `path` is answered with: the file there, or else `index.html`. The files are
/// those in `dir`, which are read each time, or the built-in ones without it. `None` when `dir`
/// has no `index.html`: it is no web UI then, and nothing in it is served.
pub(super) fn get(dir: Option<&Path>, path: &str) -> Option<Asset> {
    if dir.is_some_and(|dir| !dir.join(INDEX).is_file()) {
        return None;
    }
    let name = path.strip_prefix('/').unwrap_or(path);
    let (name, bytes) = match read(dir, name) {
        Some(bytes) => (name, bytes),
        None => (INDEX, read(dir, INDEX)?),
    };
    Some(Asset {
        content_type: content_type(name),
        cache_control: if name.starts_with("assets/") {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        },
        bytes,
    })
}

fn read(dir: Option<&Path>, name: &str) -> Option<Cow<'static, [u8]>> {
    let Some(dir) = dir else {
        let (_, bytes) = BUILT_IN.iter().find(|(built, _)| *built == name)?;
        return Some(Cow::Borrowed(bytes));
    };
    // The name is from the network: it may neither climb out of `dir` nor name a hidden file.
    // Links in `dir` are followed, wherever its owner made them lead.
    if name
        .split('/')
        .any(|part| part.is_empty() || part.starts_with('.'))
    {
        return None;
    }
    let path = dir.join(name);
    // Reading a directory fails, but reading a pipe would wait for someone to write to it.
    if !fs::metadata(&path).ok()?.is_file() {
        return None;
    }
    fs::read(path).ok().map(Cow::Owned)
}

fn content_type(name: &str) -> &'static str {
    let extension = name.rsplit_once('.').map_or("", |(_, extension)| extension);
    match extension {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "wasm" => "application/wasm",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}
