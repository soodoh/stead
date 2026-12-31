//! The T3 store reader: what T3 Code on this machine knows about the Harness sessions, for
//! Migration's metadata overlay (ADR 0017). T3 isn't a Harness, so it isn't in
//! `stead-harness`.
//!
//! [`read`] opens `statev2.sqlite` read-only and takes metadata only. It never reads messages,
//! turn items, T3's Runs or its full-text index. It reads a store only at the schema versions
//! in [`TESTED_SCHEMA_VERSIONS`].
//!
//! Reading never changes the database. When T3 isn't running, SQLite may still create the
//! `-wal` and `-shm` files beside it, which a WAL database is read through.

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Deserialize;
use stead_harness::NativeSessionId;

mod settings;
mod summary;
mod threads;

/// The T3 schema versions the reader was tested on. A store's version is the highest
/// migration T3 has applied to it.
pub const TESTED_SCHEMA_VERSIONS: &[i64] = &[164, 185];

/// How long a read waits for a lock T3 holds.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Where T3 keeps its files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    /// T3's data directory, `~/.t3/userdata` unless `T3CODE_HOME` says otherwise.
    pub userdata: PathBuf,
    /// The user's home directory, under which the Harnesses keep theirs.
    pub user_home: PathBuf,
}

impl Location {
    /// Where T3 keeps its files for this process's user. `None` without a `HOME`.
    pub fn local() -> Option<Self> {
        // Only a relative `T3CODE_HOME` needs the working directory.
        let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        Self::resolve(|name| env::var_os(name), &cwd)
    }

    /// Like [`Location::local`], from the environment `variable` reads and the working
    /// directory `cwd`. It follows T3 0.1 in how it takes `T3CODE_HOME`.
    pub fn resolve(variable: impl Fn(&str) -> Option<OsString>, cwd: &Path) -> Option<Self> {
        let user_home = PathBuf::from(variable("HOME").filter(|home| !home.is_empty())?);
        let t3 = variable("T3CODE_HOME").unwrap_or_default();
        let t3 = match t3.to_str().map(str::trim) {
            Some("") => user_home.join(".t3"),
            Some(path) => expand_home(path, &user_home, cwd),
            None => cwd.join(t3),
        };
        Some(Self {
            userdata: t3.join("userdata"),
            user_home,
        })
    }
}

/// A path as T3 takes it: `~` is the user's home, and a relative path is under `base`.
fn expand_home(path: &str, user_home: &Path, base: &Path) -> PathBuf {
    match path.strip_prefix('~') {
        Some("") => user_home.to_owned(),
        Some(rest) if rest.starts_with('/') => user_home.join(&rest[1..]),
        _ => base.join(path),
    }
}

/// What reading the T3 store found.
#[derive(Debug, PartialEq, Eq)]
pub enum T3Read {
    /// There is no store.
    NotFound,
    /// The store's schema isn't one the reader was tested on, so none of it was read.
    Unsupported(UnsupportedSchema),
    /// What the store holds.
    Read(Overlay),
}

/// A store at a schema version the reader wasn't tested on. It displays as the notice to
/// show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnsupportedSchema {
    /// The store's schema version, if it records one.
    pub found: Option<i64>,
}

impl fmt::Display for UnsupportedSchema {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.found {
            Some(found) => write!(f, "T3's store has schema version {found}")?,
            None => f.write_str("T3's store records no schema version")?,
        }
        f.write_str(", and this Steady was tested on ")?;
        for (index, version) in TESTED_SCHEMA_VERSIONS.iter().enumerate() {
            let separator = if index == 0 { "" } else { ", " };
            write!(f, "{separator}{version}")?;
        }
        Ok(())
    }
}

/// The metadata of a store.
#[derive(Debug, PartialEq, Eq)]
pub struct Overlay {
    /// The store's schema version.
    pub schema_version: i64,
    /// T3's provider instances whose Harness Stead has, by id.
    pub instances: Vec<ProviderInstance>,
    /// T3's threads that aren't deleted, oldest first.
    pub threads: Vec<T3Thread>,
    /// What the reader couldn't make sense of, and how often.
    pub problems: Problems,
}

/// Each problem met while reading, and how many times. A problem's text is fixed, so it never
/// holds anything from the store.
pub type Problems = BTreeMap<&'static str, usize>;

/// One of T3's provider instances: a way it runs a Harness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderInstance {
    /// Its id in T3's settings.
    pub id: String,
    /// The Harness it runs.
    pub harness: Harness,
    /// The directory that Harness keeps its files in under this instance: an absolute path,
    /// which may not exist.
    pub home: PathBuf,
}

/// One T3 thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct T3Thread {
    /// T3's id for it, which `subagent_of` and `forked_from` refer to.
    pub id: String,
    /// Its title.
    pub title: String,
    /// Its Project, unless T3 no longer has it.
    pub project: Option<T3Project>,
    /// The worktree it worked in, when that isn't its Project's own directory.
    pub worktree: Option<Worktree>,
    /// Whether it's pinned.
    pub pinned: bool,
    /// Whether it's done with: T3 settled it or archived it.
    pub archived: bool,
    /// The PRs linked to it.
    pub pull_requests: Vec<PullRequest>,
    /// Its native sessions, in the order it first used them. Most Subagent threads have none,
    /// since their Harness keeps them inside their parent's session.
    pub sessions: Vec<NativeSession>,
    /// The parent thread's id, for a Subagent thread.
    pub subagent_of: Option<String>,
    /// The id of the thread it was forked from. Where in that thread the fork happened isn't
    /// returned: T3 records it as the id of one of T3's Runs or of a provider turn, which only
    /// T3's Runs and turns resolve, and the reader doesn't read those.
    pub forked_from: Option<String>,
    /// For a thread a workflow started, whether that workflow's Run has ended.
    pub workflow_run_ended: Option<bool>,
}

/// A T3 Project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct T3Project {
    /// Its title.
    pub title: String,
    /// The directory of its repository.
    pub root: PathBuf,
}

/// A worktree a thread worked in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Worktree {
    /// Its directory, which may be gone.
    pub path: PathBuf,
    /// Its branch.
    pub branch: Option<String>,
}

/// A PR linked to a thread.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PullRequest {
    /// The forge's host.
    pub host: String,
    /// The repository, as `owner/name`.
    pub repository: String,
    /// The PR's number in that repository.
    pub number: u64,
    /// Its web address.
    pub url: String,
}

/// A Harness session a thread used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeSession {
    /// T3's driver that ran it, such as `claudeAgent`: the provider in T3's (provider,
    /// native id).
    pub driver: String,
    /// The id of the provider instance that ran it.
    pub instance: String,
    /// The Harness it belongs to, if Stead has it.
    pub harness: Option<Harness>,
    /// The Harness's own id for the session.
    pub native_id: NativeSessionId,
}

/// A Harness Stead drives, as far as T3 can run it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Harness {
    /// Claude Code.
    Claude,
    /// Codex.
    Codex,
    /// Antigravity.
    Agy,
    /// pi.
    Pi,
    /// opencode.
    Opencode,
    /// Gemini CLI.
    GeminiCli,
    /// GitHub Copilot CLI.
    Copilot,
}

impl Harness {
    fn name(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Agy => "agy",
            Self::Pi => "pi",
            Self::Opencode => "opencode",
            Self::GeminiCli => "Gemini CLI",
            Self::Copilot => "Copilot",
        }
    }

    /// The Harness a T3 driver runs, when the driver alone says so.
    fn of_driver(driver: &str) -> Option<Self> {
        match driver {
            "claudeAgent" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "antigravity" => Some(Self::Agy),
            "pi" => Some(Self::Pi),
            "opencode" => Some(Self::Opencode),
            "githubCopilot" => Some(Self::Copilot),
            _ => None,
        }
    }
}

/// Why a store that's there couldn't be read.
#[derive(Debug)]
pub enum ReadError {
    /// SQLite failed.
    Sqlite(rusqlite::Error),
    /// A file couldn't be read.
    Io(io::Error),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(error) => error.fmt(f),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ReadError {}

impl From<rusqlite::Error> for ReadError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<io::Error> for ReadError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Reads the store at `location`, changing nothing in it.
pub fn read(location: &Location) -> Result<T3Read, ReadError> {
    let database = location.userdata.join("statev2.sqlite");
    if !database.try_exists()? {
        return Ok(T3Read::NotFound);
    }
    let connection = Connection::open_with_flags(
        &database,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    // One transaction, so that everything read is of one moment while T3 goes on writing.
    let snapshot = connection.unchecked_transaction()?;
    let found = schema_version(&snapshot)?;
    match found {
        Some(schema_version) if TESTED_SCHEMA_VERSIONS.contains(&schema_version) => {
            let mut problems = Problems::new();
            let settings::Providers {
                instances,
                harnesses,
            } = settings::providers(location, &mut problems)?;
            let threads = threads::read(&snapshot, &harnesses, &mut problems)?;
            Ok(T3Read::Read(Overlay {
                schema_version,
                instances,
                threads,
                problems,
            }))
        }
        _ => Ok(T3Read::Unsupported(UnsupportedSchema { found })),
    }
}

fn count(problems: &mut Problems, problem: &'static str) {
    *problems.entry(problem).or_default() += 1;
}

/// The highest migration applied to the store, if it records any.
fn schema_version(connection: &Connection) -> rusqlite::Result<Option<i64>> {
    let records_migrations = connection
        .query_row(
            "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'effect_sql_migrations'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !records_migrations {
        return Ok(None);
    }
    connection.query_row(
        "SELECT max(migration_id) FROM effect_sql_migrations",
        [],
        |row| row.get(0),
    )
}
