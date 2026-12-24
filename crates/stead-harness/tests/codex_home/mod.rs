//! The Codex home recorded in `fixtures/codex/<version>/session/`.

use std::path::PathBuf;

use stead_harness::codex::CodexReader;

pub const VERSION: &str = "0.180.0";

pub fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/codex")
}

pub fn recorded() -> CodexReader {
    CodexReader::new(fixtures().join(VERSION).join("session"))
}
