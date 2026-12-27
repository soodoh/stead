//! Gemini homes for the tests, built in a temporary directory.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::Value;
use stead_harness::NativeSessionId;
use stead_harness::gemini::GeminiReader;
use stead_harness::reader::{SessionEvent, SessionReader};
use tempfile::TempDir;

use crate::session_checks::check_home;

pub const VERSION: &str = "0.74.1";

pub fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/gemini")
}

/// Every recording, as its version and scenario.
pub fn recordings() -> Vec<(String, String)> {
    let mut recordings = Vec::new();
    for version in fs::read_dir(fixtures()).unwrap() {
        let version = version.unwrap();
        for entry in fs::read_dir(version.path()).unwrap() {
            let entry = entry.unwrap();
            if entry.path().is_dir() {
                let [version, scenario] =
                    [&version, &entry].map(|entry| entry.file_name().into_string().unwrap());
                recordings.push((version, scenario));
            }
        }
    }
    recordings.sort();
    recordings
}

/// A Gemini home of its own, which `GEMINI_CLI_HOME` would name.
pub struct Home(TempDir);

impl Home {
    pub fn new() -> Self {
        Self(TempDir::new().unwrap())
    }

    /// A home holding the session recorded with a real model.
    pub fn recorded() -> Self {
        Self::scenario(VERSION, "session")
    }

    /// A home holding what the Gemini CLI of `version` recorded of `scenario`.
    pub fn scenario(version: &str, scenario: &str) -> Self {
        let home = Self::new();
        copy(
            &fixtures().join(version).join(scenario),
            &home.path().join(".gemini"),
        );
        home
    }

    pub fn path(&self) -> &Path {
        self.0.path()
    }

    /// Writes a file under `.gemini/tmp/`.
    pub fn write(&self, relative: &str, contents: &str) {
        let path = self.path().join(".gemini/tmp").join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    /// Writes a log of the records under `.gemini/tmp/`.
    pub fn log(&self, relative: &str, records: &[Value]) {
        let lines: String = records.iter().map(|record| format!("{record}\n")).collect();
        self.write(relative, &lines);
    }

    /// Makes one file under `.gemini/tmp/` look as if it was last written `age` ago.
    pub fn age_one(&self, relative: &str, age: Duration) {
        age_file(&self.path().join(".gemini/tmp").join(relative), age);
    }

    /// Makes every file look as if it was last written `age` ago.
    pub fn age(&self, age: Duration) {
        for path in snapshot(self.path()).into_keys() {
            age_file(&path, age);
        }
    }

    pub fn reader(&self) -> GeminiReader {
        GeminiReader::new(self.path())
    }

    /// Everything in `session`, after the checks that every session reader has to pass.
    pub fn read(&self, session: &str) -> Vec<SessionEvent> {
        check_home(&self.reader());
        self.reader()
            .read(&NativeSessionId::new(session), None)
            .unwrap()
    }
}

fn age_file(path: &Path, age: Duration) {
    let file = File::options().write(true).open(path).unwrap();
    file.set_modified(SystemTime::now() - age).unwrap();
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let path = entry.unwrap().path();
        let target = to.join(path.file_name().unwrap());
        if path.is_dir() {
            copy(&path, &target);
        } else {
            fs::copy(&path, &target).unwrap();
        }
    }
}

/// Every file under `dir`, with its contents and when it was last changed.
pub fn snapshot(dir: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(snapshot(&path));
        } else {
            let changed = fs::metadata(&path).unwrap().modified().unwrap();
            files.insert(path.clone(), (fs::read(&path).unwrap(), changed));
        }
    }
    files
}
