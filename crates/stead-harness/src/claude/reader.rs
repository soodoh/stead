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
//! A session's id is Claude's session id. Each Subagent is a session of its own, named
//! `<session>/agent-<id>`, which holds that Subagent's conversation under its scope. The session
//! that started it only tells that it did and how it ended.
//!
//! The scope of a Subagent is the tool call that started it. Where its metadata doesn't name the
//! call, as in older versions, the conversation that started it does. If neither does, its
//! [`ParentLink`] has no scope, and its events are scoped by its own id. No other session tells of
//! one that a slash command started. One whose call failed is still told of under that call, but
//! nothing says that the two are the same.
//!
//! Even older versions kept Subagents' transcripts beside the sessions, as
//! `projects/<cwd>/agent-<id>.jsonl`, which are not listed. Before that, they wrote Subagents'
//! records into the session's own transcript. Those are left out, because nothing there tells the
//! Subagents apart.
//!
//! Discovery fails as a whole when a directory under `projects/` can't be listed.
//!
//! # Anchors
//!
//! A `claude_uuid` anchor names a record of the session that is read, or the first record of an
//! agent of a Workflow that it ran. Records are found by uuid and never by byte offset, because
//! Claude truncates transcripts in place. A message sent while Claude was working is named by the
//! uuid it was sent with, as on the live wire, rather than by its record's.
//!
//! Claude joins the messages that wait for its next Turn into one record. They are read apart
//! again, each with its own anchor, when each was a single block. Otherwise they read as one
//! message, which comes back after the anchor of any but the last, with what the caller already
//! has.
//!
//! # Events
//!
//! Claude's transcript has no record that ends a Turn, so a Turn ends when Claude answers
//! without asking for a tool, the user interrupts it, or an API error stops it. An answer that
//! Claude goes on with by itself, as after the output token limit, doesn't end it. A Turn whose
//! process died is interrupted at the next prompt, and the last one stays open.
//!
//! What a rewind took back is left out, once something new follows the rewind. So is a call that
//! Claude dropped when it was resumed after dying. What a compaction summarized stays.
//! Reading after an anchor that was taken back gives what was added after it. Lines the user ran
//! with `!`, saved to Claude's memory with `#` or sent to a remote session with `&` are left out,
//! as the adapter never sees one.

mod events;
mod notification;
mod store;
mod transcript;

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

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
        root.fork = summary.forked_from.map(|parent| ForkOrigin {
            session_id: NativeSessionId::new(parent),
            // The transcript was read a moment ago. If it can't be now, the point isn't known.
            at: transcript::fork_point(&files.transcript)
                .ok()
                .flatten()
                .map(Anchor::claude_uuid),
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
        for agent in agents_still_held(files) {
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
                subagent: agent.is_told_of().then(|| agent.scope()),
            });
            session.being_written =
                store::recently_changed(&agent.path) || (running && !agent.meta.finished);
            sessions.push(session);
        }
        sessions
    }
}

/// Fills in what `path`'s records say about `session`, and returns the rest of what they say.
fn describe_from(session: &mut DiscoveredSession, path: &Path) -> Summary {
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

/// The Subagents of the session's conversation, without those that a rewind took back.
fn agents_still_held(files: &SessionFiles) -> Vec<&Agent> {
    let mut agents: Vec<&Agent> = files.agents.iter().collect();
    if agents.is_empty() {
        return agents;
    }
    // A transcript that can't be read says nothing about rewinds, and is flagged anyway.
    let Ok(main) = transcript::records(&files.transcript) else {
        return agents;
    };
    let taken_back = TakenBack::of(&main.records, &transcript::rewound(&main.records));
    let mut removed: BTreeSet<&str> = BTreeSet::new();
    // Agents are sorted by depth, so a parent comes before the ones it started.
    agents.retain(|agent| {
        let parent = agent.meta.parent_agent_id.as_deref();
        let gone = taken_back.holds(agent) || parent.is_some_and(|id| removed.contains(id));
        if gone {
            removed.insert(&agent.id);
        }
        !gone
    });
    agents
}

/// The calls and Workflow runs that a rewind took back.
#[derive(Default)]
struct TakenBack {
    calls: BTreeSet<String>,
    runs: BTreeSet<String>,
}

impl TakenBack {
    fn of(records: &[Record], rewound: &[bool]) -> Self {
        let mut taken_back = Self::default();
        for (record, _) in records.iter().zip(rewound).filter(|(_, rewound)| **rewound) {
            if let Some(run) = record.value["toolUseResult"]["runId"].as_str() {
                taken_back.runs.insert(run.to_owned());
            }
            let blocks = record.value["message"]["content"].as_array();
            for block in blocks.into_iter().flatten() {
                if block["type"] == "tool_use"
                    && let Some(id) = block["id"].as_str()
                {
                    taken_back.calls.insert(id.to_owned());
                }
            }
        }
        taken_back
    }

    /// Whether the call or run that started the Subagent was taken back.
    fn holds(&self, agent: &Agent) -> bool {
        let call = agent.meta.tool_use_id.as_ref();
        call.is_some_and(|call| self.calls.contains(call))
            || agent
                .run
                .as_ref()
                .is_some_and(|run| self.runs.contains(run))
    }
}

/// The session a caller asked for.
struct Target {
    files: SessionFiles,
    /// The index in [`SessionFiles::agents`] of the Subagent the session id names.
    agent: Option<usize>,
}

impl Target {
    fn own(&self) -> Option<&Agent> {
        self.agent.map(|index| &self.files.agents[index])
    }

    /// The transcript of the conversation.
    fn transcript(&self) -> &Path {
        self.own()
            .map_or(&self.files.transcript, |agent| &agent.path)
    }

    /// The Subagents that this conversation started itself.
    fn children(&self) -> impl Iterator<Item = &Agent> {
        let own = self.own().map(|agent| agent.id.as_str());
        let agents = self.files.agents.iter();
        agents.filter(move |agent| agent.meta.parent_agent_id.as_deref() == own)
    }

    /// The agents of its Workflow runs that no tool call started, whose first records show that
    /// they did.
    fn run_agents(&self) -> impl Iterator<Item = &Agent> {
        self.children()
            .filter(|agent| agent.run.is_some() && agent.meta.tool_use_id.is_none())
    }
}

impl SessionReader for ClaudeReader {
    fn read(
        &self,
        session: &NativeSessionId,
        after: Option<&Anchor>,
    ) -> Result<Vec<SessionEvent>, ReaderError> {
        let mut target = self.find(session)?;
        target.files.find_calls()?;
        let path = target.transcript();
        let main = transcript::records(path).map_err(|source| io_error(path, source))?;
        if main.undecodable {
            return Err(ReaderError::Flagged(undecodable()));
        }
        let main = main.records;
        let rewound = transcript::rewound(&main);
        let taken_back = TakenBack::of(&main, &rewound);
        let mut starts: Vec<(Record, &Agent)> = Vec::new();
        for agent in target.run_agents() {
            let first =
                transcript::first(&agent.path).map_err(|source| io_error(&agent.path, source))?;
            starts.extend(first.map(|first| (first, agent)));
        }
        starts.sort_by_key(|(record, _)| record.order);

        let mut sources = Vec::with_capacity(main.len() + starts.len());
        let mut starts = starts.into_iter().peekable();
        let start_of = |(record, agent)| Source {
            record,
            rewound: taken_back.holds(agent),
            starts: Some(agent),
        };
        for (record, rewound) in main.into_iter().zip(rewound) {
            while let Some(earlier) =
                starts.next_if(|(start, _)| transcript::precedes(start.order, &record))
            {
                sources.push(start_of(earlier));
            }
            sources.push(Source {
                record,
                rewound,
                starts: None,
            });
        }
        sources.extend(starts.map(start_of));

        let start = match after {
            Some(anchor) => {
                let found = (anchor.kind == AnchorKind::ClaudeUuid)
                    .then(|| start_after(&sources, &anchor.value))
                    .flatten();
                found.ok_or_else(|| ReaderError::AnchorNotFound(anchor.clone()))?
            }
            None => 0,
        };
        let calls = target
            .children()
            .filter_map(|agent| agent.meta.tool_use_id.as_deref())
            .collect();
        let scope = target.own().map(Agent::scope);
        Ok(events::map(&sources, start, scope, &calls))
    }

    fn discover(&self) -> Result<Vec<DiscoveredSession>, ReaderError> {
        let live = store::live_sessions(&self.home);
        Ok(store::sessions(&self.home)?
            .into_iter()
            .flat_map(|mut files| {
                // This only fails for a transcript that can't be read, which is flagged below.
                let _ = files.find_calls();
                self.describe(&files, &live)
            })
            .collect())
    }
}

impl GrowthCheck for ClaudeReader {
    /// Looks at the end of the transcript, and reads the session only when there may be
    /// something after the anchor.
    fn has_grown(&self, session: &NativeSessionId, after: &Anchor) -> Result<bool, ReaderError> {
        let target = self.find(session)?;
        let path = target.transcript();
        let not_found = || ReaderError::AnchorNotFound(after.clone());
        if after.kind != AnchorKind::ClaudeUuid || after.value.is_empty() {
            return Err(not_found());
        }
        let mut starts = Vec::new();
        for agent in target.run_agents() {
            let first =
                transcript::first(&agent.path).map_err(|source| io_error(&agent.path, source))?;
            starts.extend(first);
        }

        let found = transcript::find(path, &after.value).map_err(|err| io_error(path, err))?;
        let in_transcript = found.is_some();
        let timestamp = match found {
            Some(timestamp) => timestamp,
            None => {
                let start = starts.iter().find(|start| start.anchor() == after.value);
                start.ok_or_else(not_found)?.timestamp
            }
        };
        let since = millis(timestamp);

        let own = in_transcript.then_some(after.value.as_str());
        let may_have = starts
            .iter()
            .any(|start| start.anchor() != after.value && start.order >= since)
            || transcript::may_have_grown(path, own, since).map_err(|err| io_error(path, err))?;
        // Which records give events depends on what came before them, so reading decides.
        Ok(may_have && !self.read(session, Some(after))?.is_empty())
    }
}

/// Where the sources after the anchor `uuid` start.
fn start_after(sources: &[Source<'_>], uuid: &str) -> Option<usize> {
    let anchored = |source: &Source<'_>| source.record.anchor() == uuid;
    let holds = |source: &Source<'_>| transcript::joined(&source.record.value).any(|it| it == uuid);
    match sources.iter().position(anchored) {
        Some(place) => Some(place + 1),
        // A later message holds this one too, so it comes back whole.
        None => sources.iter().position(holds),
    }
}

fn io_error(path: &Path, source: io::Error) -> ReaderError {
    ReaderError::Io {
        path: path.to_owned(),
        source,
    }
}

impl Agent {
    /// Whether the conversation that started the Subagent tells that it did, under its scope.
    fn is_told_of(&self) -> bool {
        self.meta.tool_use_id.is_some() || self.run.is_some()
    }

    /// The scope the Subagent's events carry: the tool call that started it, as on the live
    /// wire, or its own id when no one call did, as for a Workflow's agents, or none is known.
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
