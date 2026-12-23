//! The reader of GitHub Copilot CLI's sessions, which serves Migration.
//!
//! A Copilot home holds a directory per session, `session-state/<uuid>/`, with the append-only
//! event log `events.jsonl` and `workspace.yaml`, which describes the session. Subagents run
//! inside their parent's session, so their events are in its log. The files are only ever read.
//!
//! Changes of Copilot's mode, such as entering plan mode, are not read.

mod events;
mod history;
mod tools;

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;
use yaml_rust2::{Yaml, YamlLoader};

use self::history::Record;
use crate::event::{Anchor, AnchorKind, NativeSessionId};
use crate::reader::{
    DiscoveredSession, FlagReason, ForkOrigin, ParentLink, ReaderError, SessionEvent, SessionReader,
};
use crate::time::Timestamp;

/// Reads the sessions of one Copilot home.
#[derive(Debug, Clone)]
pub struct CopilotReader {
    home: PathBuf,
}

impl CopilotReader {
    /// Creates a reader of the sessions in `home`, the directory Copilot gets as
    /// `COPILOT_HOME`.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }

    /// The home Copilot uses when a profile sets none: `$COPILOT_HOME`, or else `.copilot`
    /// in the user's home directory.
    pub fn default_home() -> Option<PathBuf> {
        std::env::var_os("COPILOT_HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|home| home.join(".copilot")))
    }

    fn sessions(&self) -> PathBuf {
        self.home.join("session-state")
    }

    /// The directory of a session the home holds.
    fn session_dir(&self, session: &NativeSessionId) -> Result<PathBuf, ReaderError> {
        let dir = self.sessions().join(session.as_str());
        if is_session_id(session.as_str()) && dir.is_dir() {
            Ok(dir)
        } else {
            Err(ReaderError::SessionNotFound(session.clone()))
        }
    }
}

impl SessionReader for CopilotReader {
    fn read(
        &self,
        session: &NativeSessionId,
        after: Option<&Anchor>,
    ) -> Result<Vec<SessionEvent>, ReaderError> {
        let records = history::load(&self.session_dir(session)?)?;
        // The index of the first record to return.
        let from = match after {
            None => 0,
            Some(anchor) => records
                .iter()
                .position(|record| {
                    anchor.kind == AnchorKind::CopilotEventId && record.id == anchor.value
                })
                .map(|index| index + 1)
                .ok_or_else(|| ReaderError::AnchorNotFound(anchor.clone()))?,
        };
        let events = events::map(&records).into_iter();
        Ok(events
            .filter(|(index, _)| *index >= from)
            .map(|(_, event)| event)
            .collect())
    }

    fn discover(&self) -> Result<Vec<DiscoveredSession>, ReaderError> {
        let sessions = self.sessions();
        let entries = match fs::read_dir(&sessions) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(history::io_error(&sessions, err)),
        };
        let mut found = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|err| history::io_error(&sessions, err))?;
            let name: OsString = entry.file_name();
            // Copilot keeps its own directories beside the sessions.
            if let Some(name) = name.to_str()
                && is_session_id(name)
                && entry.path().is_dir()
            {
                found.push(describe(NativeSessionId::new(name), &entry.path()));
            }
        }
        found.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        Ok(found)
    }
}

fn is_session_id(name: &str) -> bool {
    name.len() == 36 && Uuid::try_parse(name).is_ok()
}

/// What Migration learns about the session in `dir`.
fn describe(session_id: NativeSessionId, dir: &Path) -> DiscoveredSession {
    let mut session = DiscoveredSession::new(session_id);
    session.being_written = is_held(dir);
    let workspace = Workspace::read(dir);
    session.title = workspace.title;
    session.cwd = workspace.cwd;
    session.created_at = workspace.created_at;
    session.updated_at = workspace.updated_at;

    let records = match history::load(dir) {
        Ok(records) => records,
        Err(ReaderError::Flagged(reason)) => {
            session.flagged = Some(reason);
            return session;
        }
        Err(err) => {
            let detail = err.to_string();
            session.flagged = Some(FlagReason::Undecodable { detail });
            return session;
        }
    };

    let start = records.iter().find(|record| record.kind == "session.start");
    if let Some(start) = start {
        session.created_at = session
            .created_at
            .or_else(|| start.text("startTime").and_then(timestamp));
        // A helper a session starts to carry on after it, such as `rem-agent`, names it.
        session.parent = start
            .text("detachedFromSpawningParentSessionId")
            .map(|parent| ParentLink {
                session_id: NativeSessionId::new(parent),
                subagent: None,
            });
    }
    session.cwd = session
        .cwd
        .or_else(|| records.iter().rev().find_map(working_directory));
    // Copilot doesn't keep `updated_at` up to date.
    let last = records
        .iter()
        .filter_map(|record| record.timestamp.as_deref().and_then(timestamp))
        .max();
    session.updated_at = session.updated_at.max(last);
    session.fork = fork_origin(&records);
    session
}

/// The working directory a record names.
fn working_directory(record: &Record) -> Option<PathBuf> {
    let data = if record.kind == "session.context_changed" {
        &record.data
    } else {
        &record.data["context"]
    };
    data["cwd"].as_str().map(PathBuf::from)
}

/// Where a session was forked from. Copilot copies the source's events into the new session,
/// keeping their ids, and then says where they came from.
fn fork_origin(records: &[Record]) -> Option<ForkOrigin> {
    // A Fork of a Fork also holds the earlier notes, so the last one is its own.
    let (noted, source) = records
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, record)| {
            if record.kind != "session.info" || record.data["infoType"] != "fork" {
                return None;
            }
            Some((index, fork_source(record.text("message")?)?))
        })?;
    let at = events::map(&records[..noted])
        .pop()
        .and_then(|(_, event)| event.event.anchor);
    Some(ForkOrigin {
        session_id: NativeSessionId::new(source),
        at,
    })
}

/// The source's id in `Forked from "<name>" (<id>) as "<name>" (<id>).`
fn fork_source(message: &str) -> Option<&str> {
    let rest = message.strip_prefix("Forked from ")?;
    rest.match_indices(") as ").find_map(|(end, _)| {
        let start = end.checked_sub(36)?;
        let id = rest.get(start..end)?;
        (rest[..start].ends_with('(') && is_session_id(id)).then_some(id)
    })
}

/// What `workspace.yaml` says about a session. A member it doesn't hold, or a file that
/// can't be read, leaves `None`, and the event log fills in what it can.
#[derive(Default)]
struct Workspace {
    title: Option<String>,
    cwd: Option<PathBuf>,
    created_at: Option<Timestamp>,
    updated_at: Option<Timestamp>,
}

impl Workspace {
    fn read(dir: &Path) -> Self {
        let Ok(text) = fs::read_to_string(dir.join("workspace.yaml")) else {
            return Self::default();
        };
        let Ok(documents) = YamlLoader::load_from_str(&text) else {
            return Self::default();
        };
        let Some(document) = documents.first() else {
            return Self::default();
        };
        let text = |key: &str| {
            let value = match document {
                Yaml::Hash(members) => members.get(&Yaml::String(key.to_owned())),
                _ => None,
            };
            value
                .and_then(Yaml::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        };
        Self {
            // Older versions wrote the title as `summary`.
            title: text("name").or_else(|| text("summary")).map(str::to_owned),
            cwd: text("cwd").map(PathBuf::from),
            created_at: text("created_at").and_then(timestamp),
            updated_at: text("updated_at").and_then(timestamp),
        }
    }
}

/// The time Copilot wrote, such as `2026-12-23T07:43:33.302Z`.
fn timestamp(text: &str) -> Option<Timestamp> {
    let nanos = OffsetDateTime::parse(text, &Rfc3339)
        .ok()?
        .unix_timestamp_nanos();
    i64::try_from(nanos / 1_000_000)
        .ok()
        .map(Timestamp::from_unix_millis)
}

/// Whether a running Copilot holds the session, which it says with `inuse.<pid>.lock`. One
/// that was killed leaves the file behind.
fn is_held(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix("inuse.")?.strip_suffix(".lock"))
            .and_then(|pid| pid.parse().ok())
            .is_some_and(is_running)
    })
}

#[cfg(unix)]
fn is_running(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 is not sent; the call only checks that the process exists.
    let sent = unsafe { libc::kill(pid, 0) };
    // Another user's process is running too.
    sent == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn is_running(_pid: i32) -> bool {
    false
}
