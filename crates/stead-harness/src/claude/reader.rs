//! The session reader for Claude Code's Harness sessions.
//!
//! A Claude home, `~/.claude` or `CLAUDE_CONFIG_DIR`, holds:
//!
//! - `projects/<cwd>/<session>.jsonl`, a session's transcript, one record per line;
//! - `projects/<cwd>/<session>/subagents/agent-<id>.jsonl`, a Subagent's transcript, with
//!   `agent-<id>.meta.json` beside it. A Workflow run's agents are under
//!   `subagents/workflows/wf_<run>/`;
//! - `projects/<cwd>/<session>/custom-title.json`, the title the user gave the session;
//! - `sessions/<pid>.json`, what each running Claude process is doing.
//!
//! # Sessions
//!
//! A session's id is Claude's session id, and reading it gives its Subagents' events too, with
//! their scopes. Migration also finds each Subagent as a session of its own, named
//! `<session>/agent-<id>`, which reads as that Subagent and the ones it started.
//!
//! # Anchors
//!
//! A `claude_uuid` anchor names a record of the session or of one of its Subagents. Records are
//! found by uuid and never by byte offset, because Claude truncates transcripts in place. A
//! message sent while Claude was working is named by the uuid it was sent with, as on the live
//! wire, rather than by its record's. The records of all the files are read in one order, by the
//! times Claude gave them, and an anchor splits that order.
//!
//! # Events
//!
//! Claude's transcript has no record that ends a Turn, so a Turn ends when Claude answers
//! without asking for a tool, the user interrupts it, or an API error stops it. An answer that
//! Claude goes on with by itself, as after the output token limit, doesn't end it. A Turn that
//! was cut off fails at the next prompt, and the last one stays open.

mod events;
mod store;
mod transcript;

use std::io;
use std::path::PathBuf;

use crate::event::{Anchor, AnchorKind, NativeSessionId, SubagentScope};
use crate::reader::{
    DiscoveredSession, FlagReason, ForkOrigin, GrowthCheck, ParentLink, ReaderError, SessionEvent,
    SessionReader,
};
use crate::time::Timestamp;

use events::Source;
use store::{Agent, LiveSessions, SessionFiles};
use transcript::{Record, Summary};

/// Reads the Harness sessions in one Claude home.
#[derive(Debug, Clone)]
pub struct ClaudeReader {
    home: PathBuf,
}

impl ClaudeReader {
    /// Creates a reader for the Claude home `home`, which holds `projects/`. Claude's default
    /// is `~/.claude`, and `CLAUDE_CONFIG_DIR` names another.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }

    /// The files of `session`, and the Subagent in them that it names, if it names one.
    fn find(&self, session: &NativeSessionId) -> Result<Target, ReaderError> {
        let not_found = || ReaderError::SessionNotFound(session.clone());
        let (root, agent) = match session.as_str().split_once('/') {
            Some((root, agent)) => (
                root,
                Some(agent.strip_prefix("agent-").ok_or_else(not_found)?),
            ),
            None => (session.as_str(), None),
        };
        let mut files = store::session(&self.home, root)?.ok_or_else(not_found)?;
        if let Some(error) = files.unlisted.take() {
            return Err(error);
        }
        let agent = match agent {
            Some(id) => Some(
                files
                    .agents
                    .iter()
                    .position(|agent| agent.id == id)
                    .ok_or_else(not_found)?,
            ),
            None => None,
        };
        Ok(Target { files, agent })
    }

    fn describe(&self, files: &SessionFiles, live: &LiveSessions) -> Vec<DiscoveredSession> {
        let session_id = files.id.as_str();
        let running = live.is_writing(session_id);
        let mut root = DiscoveredSession::new(NativeSessionId::new(session_id));
        let summary = describe_from(&mut root, &files.transcript);
        root.title = store::custom_title(files)
            .or(summary.custom_title)
            .or(summary.ai_title);
        root.fork = summary.forked_from.map(|(parent, at)| ForkOrigin {
            session_id: NativeSessionId::new(parent),
            at: at.map(Anchor::claude_uuid),
        });
        if let Some(error) = &files.unlisted {
            root.flagged = Some(FlagReason::Undecodable {
                detail: error.to_string(),
            });
        }
        root.being_written = running
            || store::recently_changed(&files.transcript)
            || files
                .agents
                .iter()
                .any(|agent| store::recently_changed(&agent.path));

        let mut sessions = vec![root];
        for agent in &files.agents {
            let id = format!("{session_id}/agent-{}", agent.id);
            let mut session = DiscoveredSession::new(NativeSessionId::new(id));
            describe_from(&mut session, &agent.path);
            session.title.clone_from(&agent.meta.description);
            let parent = match &agent.meta.parent_agent_id {
                Some(parent) => format!("{session_id}/agent-{parent}"),
                None => session_id.to_owned(),
            };
            session.parent = Some(ParentLink {
                session_id: NativeSessionId::new(parent),
                subagent: Some(agent.scope()),
            });
            session.being_written =
                store::recently_changed(&agent.path) || (running && !agent.meta.finished);
            sessions.push(session);
        }
        sessions
    }
}

/// Fills in what `path`'s records say about `session`, and returns the rest of what they say.
fn describe_from(session: &mut DiscoveredSession, path: &std::path::Path) -> Summary {
    match transcript::summary(path) {
        Ok(summary) => {
            session.cwd.clone_from(&summary.cwd);
            session.created_at = summary.created_at;
            session.updated_at = summary.updated_at;
            if summary.undecodable {
                session.flagged = Some(undecodable());
            }
            summary
        }
        Err(err) => {
            session.flagged = Some(FlagReason::Undecodable {
                detail: err.to_string(),
            });
            Summary::default()
        }
    }
}

/// Why a transcript of which no line is JSON can't be read.
fn undecodable() -> FlagReason {
    FlagReason::Undecodable {
        detail: "none of its lines is a JSON record".to_owned(),
    }
}

/// The session a caller asked for.
struct Target {
    files: SessionFiles,
    /// The index in [`SessionFiles::agents`] of the Subagent the session id names.
    agent: Option<usize>,
}

impl Target {
    /// The transcript of the session itself, and the Subagents that are part of it.
    fn parts(&self) -> (&std::path::Path, Vec<&Agent>) {
        let agents = &self.files.agents;
        let Some(own) = self.agent.map(|index| &agents[index]) else {
            return (&self.files.transcript, agents.iter().collect());
        };
        let mut family = vec![own.id.as_str()];
        let mut descendants = Vec::new();
        // Agents are sorted by depth, so a parent comes before the ones it started.
        for agent in agents {
            let parent = agent.meta.parent_agent_id.as_deref();
            if parent.is_some_and(|parent| family.contains(&parent)) {
                family.push(&agent.id);
                descendants.push(agent);
            }
        }
        (&own.path, descendants)
    }
}

impl SessionReader for ClaudeReader {
    fn read(
        &self,
        session: &NativeSessionId,
        after: Option<&Anchor>,
    ) -> Result<Vec<SessionEvent>, ReaderError> {
        let target = self.find(session)?;
        let (path, agents) = target.parts();
        let own = target.agent.map(|index| target.files.agents[index].scope());
        let main = transcript::records(path).map_err(|source| io_error(path, source))?;
        if main.undecodable {
            return Err(ReaderError::Flagged(undecodable()));
        }
        let main = main.records;
        let mut side: Vec<(Record, &Agent)> = Vec::new();
        for agent in agents {
            let records =
                transcript::records(&agent.path).map_err(|source| io_error(&agent.path, source))?;
            side.extend(records.records.into_iter().map(|record| (record, agent)));
        }
        // Stable, so each file keeps its own order.
        side.sort_by_key(|(record, _)| record.order);

        let mut sources = Vec::with_capacity(main.len() + side.len());
        let mut side = side.into_iter().peekable();
        for record in main {
            while let Some((earlier, agent)) =
                side.next_if(|(side, _)| transcript::precedes(side.order, &record))
            {
                sources.push(Source::subagent(earlier, agent));
            }
            sources.push(Source::main(record, own.clone()));
        }
        sources.extend(side.map(|(record, agent)| Source::subagent(record, agent)));

        let start = match after {
            Some(anchor) => {
                let found = (anchor.kind == AnchorKind::ClaudeUuid)
                    .then(|| {
                        sources
                            .iter()
                            .position(|source| source.record.anchor() == anchor.value)
                    })
                    .flatten();
                found.ok_or_else(|| ReaderError::AnchorNotFound(anchor.clone()))? + 1
            }
            None => 0,
        };
        Ok(events::map(sources, start, own.is_none()))
    }

    /// A directory under `projects/` that can't be listed fails discovery as a whole, so that no
    /// session is left out unnoticed.
    fn discover(&self) -> Result<Vec<DiscoveredSession>, ReaderError> {
        let live = store::live_sessions(&self.home);
        Ok(store::sessions(&self.home)?
            .iter()
            .flat_map(|files| self.describe(files, &live))
            .collect())
    }
}

impl GrowthCheck for ClaudeReader {
    /// Looks at the end of each transcript, and reads the session only when there may be
    /// something after the anchor.
    fn has_grown(&self, session: &NativeSessionId, after: &Anchor) -> Result<bool, ReaderError> {
        let target = self.find(session)?;
        let (path, agents) = target.parts();
        let not_found = || ReaderError::AnchorNotFound(after.clone());
        if after.kind != AnchorKind::ClaudeUuid || after.value.is_empty() {
            return Err(not_found());
        }
        let files = || std::iter::once(path).chain(agents.iter().map(|agent| agent.path.as_path()));

        let mut anchor = None;
        for (index, path) in files().enumerate() {
            let found = transcript::find(path, &after.value).map_err(|err| io_error(path, err))?;
            if let Some(timestamp) = found {
                anchor = Some((index, timestamp));
                break;
            }
        }
        let (anchor_file, timestamp) = anchor.ok_or_else(not_found)?;

        for (index, path) in files().enumerate() {
            let own = (index == anchor_file).then_some(after.value.as_str());
            // A file last changed before the anchor was written holds nothing newer.
            if own.is_none() && store::changed_before(path, timestamp) {
                continue;
            }
            let may_have = transcript::may_have_grown(path, own, millis(timestamp))
                .map_err(|err| io_error(path, err))?;
            // Which records give events depends on what came before them, so reading decides.
            if may_have {
                return Ok(!self.read(session, Some(after))?.is_empty());
            }
        }
        Ok(false)
    }
}

fn io_error(path: &std::path::Path, source: io::Error) -> ReaderError {
    ReaderError::Io {
        path: path.to_owned(),
        source,
    }
}

impl Agent {
    /// The scope the Subagent's events carry: the tool call that started it, as on the live
    /// wire, or its own id when no one call did, as for a Workflow's agents.
    fn scope(&self) -> SubagentScope {
        match &self.meta.tool_use_id {
            Some(call) => SubagentScope::new(call.as_str()),
            None => SubagentScope::new(format!("agent-{}", self.id)),
        }
    }
}

/// The time of a record that has one.
fn millis(timestamp: Option<Timestamp>) -> i64 {
    timestamp.map_or(0, Timestamp::unix_millis)
}
