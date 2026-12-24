//! Where the files of a Claude home are, and what its running processes say.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::Deserialize;

use crate::reader::{ReaderError, changed_within};

use super::{io_error, transcript};

/// How recently a transcript must have changed for it to count as being written.
const WRITTEN_WITHIN: Duration = Duration::from_secs(60);

/// The files of one session.
pub(super) struct SessionFiles {
    pub(super) id: String,
    pub(super) transcript: PathBuf,
    /// Its Subagents, the ones nearest to the session first.
    pub(super) agents: Vec<Agent>,
    /// Why the Subagents couldn't all be listed.
    pub(super) unlisted: Option<ReaderError>,
}

/// One Subagent's files.
pub(super) struct Agent {
    pub(super) id: String,
    pub(super) path: PathBuf,
    pub(super) meta: Meta,
    /// The Workflow run it belongs to, such as `wf_1`.
    pub(super) run: Option<String>,
}

/// What `agent-<id>.meta.json` says.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Meta {
    pub(super) agent_type: Option<String>,
    pub(super) description: Option<String>,
    /// The call that started it. [`SessionFiles::find_calls`] fills it in where it is missing.
    pub(super) tool_use_id: Option<String>,
    pub(super) parent_agent_id: Option<String>,
    spawn_depth: u32,
    pub(super) finished: bool,
}

impl SessionFiles {
    /// Fills in the calls that started the Subagents whose metadata names none, from the
    /// conversations that started them. Older versions wrote metadata without the call, or none
    /// at all. No call started a Workflow's agents.
    pub(super) fn find_calls(&mut self) -> Result<(), ReaderError> {
        let lacks_call = |agent: &Agent| agent.run.is_none() && agent.meta.tool_use_id.is_none();
        let lacking = self.agents.iter().filter(|agent| lacks_call(agent));
        let parents: BTreeSet<Option<String>> = lacking
            .map(|agent| agent.meta.parent_agent_id.clone())
            .collect();
        for parent in parents {
            let path = match &parent {
                Some(id) => {
                    let agent = self.agents.iter().find(|agent| agent.id == *id);
                    agent.map(|agent| &agent.path)
                }
                None => Some(&self.transcript),
            };
            let Some(path) = path else {
                continue;
            };
            let mut calls = transcript::subagent_calls(path).map_err(|err| io_error(path, err))?;
            for agent in &mut self.agents {
                if lacks_call(agent) && agent.meta.parent_agent_id == parent {
                    agent.meta.tool_use_id = calls.remove(&agent.id);
                }
            }
        }
        Ok(())
    }
}

/// The session `id`, or `None` when the home holds no such session.
pub(super) fn session(home: &Path, id: &str) -> Result<Option<SessionFiles>, ReaderError> {
    // Anything but a plain name would lead out of the home.
    let mut components = Path::new(id).components();
    if !matches!(components.next(), Some(Component::Normal(name)) if name == id) {
        return Ok(None);
    }
    let name = format!("{id}.jsonl");
    let transcripts = entries(&home.join("projects"))?
        .into_iter()
        .map(|project| project.join(&name))
        .filter(|path| path.is_file());
    Ok(newest(transcripts).map(|transcript| files(id.to_owned(), transcript)))
}

/// Every session in the home, by id.
pub(super) fn sessions(home: &Path) -> Result<Vec<SessionFiles>, ReaderError> {
    let mut transcripts: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for project in entries(&home.join("projects"))? {
        if !project.is_dir() {
            continue;
        }
        for path in entries(&project)? {
            let name = path.file_name().and_then(|name| name.to_str());
            // Older versions kept Subagents' transcripts here too.
            if let Some(id) = name.and_then(|name| name.strip_suffix(".jsonl"))
                && !id.starts_with("agent-")
                && path.is_file()
            {
                transcripts.entry(id.to_owned()).or_default().push(path);
            }
        }
    }
    Ok(transcripts
        .into_iter()
        .filter_map(|(id, paths)| Some((id, newest(paths)?)))
        .map(|(id, transcript)| files(id, transcript))
        .collect())
}

/// The same session can be kept under two working directories. The one changed last counts.
fn newest(paths: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    paths.into_iter().max_by_key(|path| modified(path))
}

fn files(id: String, transcript: PathBuf) -> SessionFiles {
    let subagents = transcript.with_extension("").join("subagents");
    let mut agents = Vec::new();
    let unlisted = list_agents(&subagents, &mut agents).err();
    agents.sort_by(|a, b| (a.meta.spawn_depth, &a.id).cmp(&(b.meta.spawn_depth, &b.id)));
    SessionFiles {
        id,
        transcript,
        agents,
        unlisted,
    }
}

fn list_agents(subagents: &Path, agents: &mut Vec<Agent>) -> Result<(), ReaderError> {
    add_agents(subagents, None, agents)?;
    for run in entries(&subagents.join("workflows"))? {
        if let Some(name) = run.file_name().and_then(|name| name.to_str()) {
            add_agents(&run, Some(name), agents)?;
        }
    }
    Ok(())
}

fn add_agents(dir: &Path, run: Option<&str>, agents: &mut Vec<Agent>) -> Result<(), ReaderError> {
    for path in entries(dir)? {
        let id = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("agent-")?.strip_suffix(".jsonl"));
        let Some(id) = id.map(str::to_owned) else {
            continue;
        };
        // A Subagent is still read without its metadata.
        let meta = read_json(&path.with_extension("meta.json")).unwrap_or_default();
        agents.push(Agent {
            id,
            path,
            meta,
            run: run.map(str::to_owned),
        });
    }
    Ok(())
}

/// The paths in a directory, or none when there is no such directory.
fn entries(dir: &Path) -> Result<Vec<PathBuf>, ReaderError> {
    let read = || -> io::Result<Vec<PathBuf>> {
        fs::read_dir(dir)?.map(|entry| Ok(entry?.path())).collect()
    };
    match read() {
        Ok(mut paths) => {
            paths.sort();
            Ok(paths)
        }
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(Vec::new())
        }
        Err(err) => Err(io_error(dir, err)),
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// The title in `custom-title.json`, which Claude writes when the session is renamed.
pub(super) fn custom_title(files: &SessionFiles) -> Option<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Sidecar {
        custom_title: String,
    }
    let dir = files.transcript.with_extension("");
    let sidecar: Sidecar = read_json(&dir.join("custom-title.json"))?;
    Some(sidecar.custom_title).filter(|title| !title.is_empty())
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|file| file.modified()).ok()
}

/// Whether the file at `path` changed a moment ago.
pub(super) fn recently_changed(path: &Path) -> bool {
    changed_within(path, WRITTEN_WITHIN)
}

/// The sessions that a running Claude process is working on.
pub(super) struct LiveSessions(BTreeSet<String>);

impl LiveSessions {
    pub(super) fn is_writing(&self, session: &str) -> bool {
        self.0.contains(session)
    }
}

/// Reads `sessions/<pid>.json`, which each Claude process keeps about itself. Claude removes it
/// when it exits, but not when it is killed.
pub(super) fn live_sessions(home: &Path) -> LiveSessions {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Entry {
        pid: i32,
        session_id: String,
        status: Option<String>,
        /// When the process started, as the system counts it.
        proc_start: Option<String>,
    }
    let working = entries(&home.join("sessions"))
        .unwrap_or_default()
        .iter()
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .filter_map(|path| read_json::<Entry>(path))
        // A version that reports no status may be in the middle of a Turn.
        .filter(|entry| entry.status.as_deref() != Some("idle"))
        .filter(|entry| is_running(entry.pid, entry.proc_start.as_deref()))
        .map(|entry| entry.session_id)
        .collect();
    LiveSessions(working)
}

/// Whether the process `pid` is running and, where the system can tell, is the one that started
/// at `started` rather than a later one with the same pid.
#[cfg(unix)]
fn is_running(pid: i32, started: Option<&str>) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 is not sent; the call only checks that the process exists.
    let sent = unsafe { libc::kill(pid, 0) };
    // Another user's process is running too.
    let exists = sent == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    exists && started.is_none_or(|started| start_time(pid).is_none_or(|now| now == started))
}

#[cfg(not(unix))]
fn is_running(_pid: i32, _started: Option<&str>) -> bool {
    false
}

/// The start time of a process in Linux's `/proc`, or `None` where there is none.
#[cfg(unix)]
fn start_time(pid: i32) -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The process's name, in parentheses, can hold spaces. The start time is the 20th field
    // after it.
    let (_, after_name) = stat.rsplit_once(')')?;
    after_name.split_whitespace().nth(19).map(str::to_owned)
}
