//! Agy homes for the tests, built in a temporary directory.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

use rusqlite::Connection;
use stead_harness::agy::AgyReader;

/// An agy home that is deleted when dropped.
pub struct Home(PathBuf);

impl Home {
    pub fn empty() -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "stead-agy-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    /// The pinned home, last written an hour ago.
    pub fn pinned() -> Self {
        let home = Self::empty();
        copy(&fixtures().join("home"), &home.0);
        home.age(Duration::from_secs(60 * 60));
        home
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn reader(&self) -> AgyReader {
        AgyReader::new(&self.0)
    }

    pub fn database(&self, name: &str) -> PathBuf {
        self.0.join(format!("{name}.db"))
    }

    pub fn transcript(&self, conversation: &str) -> PathBuf {
        self.0.join(format!(
            "brain/{conversation}/.system_generated/logs/transcript_full.jsonl"
        ))
    }

    /// Writes a conversation's transcript, one record per line.
    pub fn write_transcript(&self, conversation: &str, records: &[serde_json::Value]) {
        let lines: String = records.iter().map(|record| format!("{record}\n")).collect();
        let path = self.transcript(conversation);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, lines).unwrap();
    }

    /// Makes every file look last written `age` ago.
    pub fn age(&self, age: Duration) {
        for path in self.files() {
            touch(&path, age);
        }
    }

    /// Every file with its bytes and modification time.
    pub fn snapshot(&self) -> Vec<(PathBuf, Vec<u8>, SystemTime)> {
        let read = |path: PathBuf| {
            let modified = fs::metadata(&path).unwrap().modified().unwrap();
            (path.clone(), fs::read(&path).unwrap(), modified)
        };
        self.files().into_iter().map(read).collect()
    }

    fn files(&self) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut dirs = vec![self.0.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    files.push(path);
                }
            }
        }
        files.sort();
        files
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The pinned files of the agy version the fixtures come from.
pub fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/agy/1.6.1")
}

/// Makes `path` look last written `age` ago.
pub fn touch(path: &Path, age: Duration) {
    let file = fs::File::options().append(true).open(path).unwrap();
    file.set_modified(SystemTime::now() - age).unwrap();
}

/// Opens a database as agy does, but without waiting for the disk.
pub fn open(path: &Path) -> Connection {
    let database = Connection::open(path).unwrap();
    database.pragma_update(None, "synchronous", "off").unwrap();
    database
}

/// Copies a pinned home, and builds the database that each `.sql` file describes.
fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let path = entry.unwrap().path();
        let target = to.join(path.file_name().unwrap());
        if path.is_dir() {
            copy(&path, &target);
        } else if path.extension().is_some_and(|extension| extension == "sql") {
            let database = open(&target.with_extension("db"));
            database.pragma_update(None, "journal_mode", "wal").unwrap();
            database
                .execute_batch(&fs::read_to_string(path).unwrap())
                .unwrap();
        } else {
            fs::copy(&path, &target).unwrap();
        }
    }
}
