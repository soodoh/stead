//! opencode homes for the tests, built in a temporary directory.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use rusqlite::{Connection, params_from_iter};
use serde_json::Value;
use stead_harness::opencode::OpencodeReader;

pub const V1: &str = "1.19.6";
pub const V2: &str = "2.6.7";

/// A Harness home holding one database, removed when dropped.
pub struct Home {
    pub path: PathBuf,
}

impl Home {
    pub fn empty() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "stead-opencode-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    /// The home as the recorded opencode left it after its `session` scenario.
    pub fn recorded(version: &str) -> Self {
        Self::scenario(version, "session")
    }

    /// The home as the recorded opencode left it after `scenario`.
    pub fn scenario(version: &str, scenario: &str) -> Self {
        let home = Self::empty();
        home.load(version, scenario);
        home
    }

    /// Adds the tables and rows recorded for `scenario` of `version` to the database.
    pub fn load(&self, version: &str, scenario: &str) {
        let mut database = self.database();
        // One commit for the lot, rather than one for each row.
        let database = database.transaction().unwrap();
        for line in fs::read_to_string(fixture(version, scenario))
            .unwrap()
            .lines()
        {
            let record: serde_json::Map<String, Value> = serde_json::from_str(line).unwrap();
            let (kind, value) = record.into_iter().next().unwrap();
            if kind == "schema" {
                database.execute_batch(value.as_str().unwrap()).unwrap();
                continue;
            }
            let row = value.as_object().unwrap();
            let columns: Vec<String> = row.keys().map(|column| format!("`{column}`")).collect();
            let values = row.values().map(|value| match value {
                Value::Null => rusqlite::types::Value::Null,
                Value::Number(number) => number.as_i64().map_or_else(
                    || rusqlite::types::Value::Real(number.as_f64().unwrap()),
                    rusqlite::types::Value::Integer,
                ),
                Value::String(text) => rusqlite::types::Value::Text(text.clone()),
                json => rusqlite::types::Value::Text(json.to_string()),
            });
            let holes = vec!["?"; row.len()].join(",");
            let insert = format!(
                "INSERT INTO {kind} ({}) VALUES ({holes})",
                columns.join(",")
            );
            database.execute(&insert, params_from_iter(values)).unwrap();
        }
        database.commit().unwrap();
    }

    pub fn database(&self) -> Connection {
        let database = Connection::open(self.path.join("opencode.db")).unwrap();
        // The rows of one table come before those of the tables they refer to.
        database.pragma_update(None, "foreign_keys", false).unwrap();
        // Tests need no flush to the disk, and most of their time would go to it.
        database.pragma_update(None, "synchronous", "OFF").unwrap();
        database
    }

    pub fn reader(&self) -> OpencodeReader {
        OpencodeReader::new(&self.path)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub fn fixture(version: &str, scenario: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/opencode")
        .join(version)
        .join(format!("{scenario}.jsonl"))
}

/// Every recording, as its version and scenario.
pub fn recordings() -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/opencode");
    let mut recordings = Vec::new();
    for version in fs::read_dir(root).unwrap() {
        let version = version.unwrap();
        for file in fs::read_dir(version.path()).unwrap() {
            let name = file.unwrap().file_name().into_string().unwrap();
            let scenario = name
                .strip_suffix(".jsonl")
                .filter(|scenario| !scenario.ends_with(".events"));
            if let Some(scenario) = scenario {
                let version = version.file_name().into_string().unwrap();
                recordings.push((version, scenario.to_owned()));
            }
        }
    }
    recordings.sort();
    recordings
}
