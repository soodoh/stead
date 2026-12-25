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
//! The scope of a Subagent is the tool call that started it, which its metadata names. An agent of
//! a Workflow has no such call, and its scope is its own id. So is that of a Subagent whose
//! metadata is gone, and its [`ParentLink`] has no scope. The conversation that started that one
//! still tells of it under its call, but nothing says that the two are the same.
//!
//! A Subagent that Claude sets to work again, with a message after it ended, starts again under the
//! same scope. When Claude resumes it before the first run's notification is stored, that run ends
//! at the resume's result with the outcome and result from the later notification that names its
//! call, or as completed without a result if none is stored. When the message had waited for it to
//! end, only its second notification shows that, so its start is told there, without the message.
//! A call that failed before its Subagent ran, such as one the user refused, starts none.
//!
//! Discovery fails as a whole when a directory under `projects/` can't be listed.
//!
//! # Supported versions
//!
//! Sessions of Claude Code 2.1.346 and newer are read. When any record in a session's transcript or
//! in one of its Subagents' names an older version, the session and its Subagents are flagged as
//! [`Unsupported`](FlagReason::Unsupported). That includes the records that a Fork copied and
//! those that a rewind took back. A session whose own transcript holds Subagents' records is
//! flagged too, because only much older versions wrote them there. When nothing names an older
//! version, the session is read. The transcripts that older versions kept in
//! `projects/<cwd>/agent-<id>.jsonl` are not sessions, so they aren't listed.
//!
//! # Anchors
//!
//! A `claude_uuid` anchor names a record of the session that is read, or one in another transcript
//! that tells of a Subagent it started. That is the first record of a Workflow's agent, or the
//! notification that a Subagent of a Subagent ended, which can be in the session's transcript.
//! Records are found by uuid and never by byte offset, because Claude truncates transcripts in
//! place. A message sent while Claude was working is named by the uuid it was sent with, as on the
//! live wire, rather than by its record's.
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
//! with `!` or saved to Claude's memory with `#` are left out, as the adapter never sees one.

mod events;
mod notification;
mod store;
mod transcript;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use crate::event::{Anchor, AnchorKind, NativeSessionId, SubagentScope};
use crate::reader::{
    DiscoveredSession, FlagReason, ForkOrigin, GrowthCheck, ParentLink, ReaderError, SessionEvent,
    SessionReader,
};
use crate::time::Timestamp;

use events::Source;
use store::{Agent, LiveSessions, SessionFiles};
use transcript::{Owner, Record, Summary};

/// Reads the Harness sessions in one Claude home.
#[derive(Debug, Clone)]
pub struct ClaudeReader {
    home: PathBuf,
    /// The length and time of change of each transcript that was found to be of supported versions.
    /// Reading a session needs that of all its Subagents, so it isn't looked up every time.
    supported: Arc<Mutex<HashMap<PathBuf, (u64, SystemTime)>>>,
}

impl ClaudeReader {
    /// Creates a reader for the Claude home `home`, which holds `projects/`. Claude's default
    /// is `~/.claude`, and `CLAUDE_CONFIG_DIR` names another.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            supported: Arc::default(),
        }
    }

    /// Computes the anchor translation map from `parent`'s `claude_uuid` anchors to `forked`'s
    /// anchors for every conversation item `forked` copied from `parent` and still holds.
    ///
    /// When Claude remaps copied UUIDs (such as the Agent SDK's `forkSession`) or writes
    /// `forkedFrom: { sessionId, messageUuid }` pointing to `parent` (such as `/branch`), each
    /// copied item maps from its `parent` anchor to its anchor in `forked` without needing
    /// `parent` on disk. When CLI `--fork-session` copies records with their original UUIDs and
    /// writes no matching `forkedFrom` (observed in Claude Code 2.1.348–2.1.354), copied items
    /// are matched against `parent` and map to themselves. Non-item records, records later
    /// rewound in `forked`, and items added after the fork are excluded.
    ///
    /// Because Claude's CLI `--fork-session` writes no transcript file until the forked process
    /// starts its first Turn (at `system/init`), call this after that Turn begins; calling it
    /// before the file exists returns [`ReaderError::SessionNotFound`].
    pub fn fork_anchor_map(
        &self,
        parent: &NativeSessionId,
        forked: &NativeSessionId,
    ) -> Result<BTreeMap<Anchor, Anchor>, ReaderError> {
        let fork_target = self.find(forked)?;
        let fork_records = self.read_records(&fork_target)?;
        let fork_rewound = transcript::rewound(&fork_records);
        if transcript::has_forked_from(&fork_records, parent.as_str()) {
            return Ok(transcript::fork_map_from_metadata(
                &fork_records,
                &fork_rewound,
                parent.as_str(),
            ));
        }
        let parent_target = self.find(parent)?;
        let parent_records = self.read_records(&parent_target)?;
        Ok(transcript::fork_map_against_parent(
            &parent_records,
            &fork_records,
            &fork_rewound,
        ))
    }

    fn read_records(&self, target: &Target) -> Result<Vec<Record>, ReaderError> {
        if let Some(reason) = self.unsupported(&target.files) {
            return Err(ReaderError::Flagged(reason));
        }
        let path = target.transcript();
        let main = transcript::records(path).map_err(|source| io_error(path, source))?;
        if main.undecodable {
            return Err(ReaderError::Flagged(undecodable()));
        }
        Ok(main.records)
    }

    /// Why the session isn't read, if an unsupported version wrote any of its transcripts.
    fn unsupported(&self, files: &SessionFiles) -> Option<FlagReason> {
        let agents = files
            .agents
            .iter()
            .map(|agent| (&agent.path, Owner::Subagent));
        let mut transcripts = std::iter::once((&files.transcript, Owner::Session)).chain(agents);
        let detail = transcripts.find_map(|(path, owner)| self.outdated(path, owner))?;
        Some(FlagReason::Unsupported { detail })
    }

    /// What tells that an unsupported version wrote the transcript. One that can't be read doesn't
    /// tell, and reading its own session fails.
    fn outdated(&self, path: &Path, owner: Owner) -> Option<String> {
        let lock = || {
            self.supported
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        };
        let file = fs::metadata(path).ok()?;
        let state = file.modified().ok().map(|changed| (file.len(), changed));
        if state.is_some() && lock().get(path) == state.as_ref() {
            return None;
        }
        let outdated = transcript::outdated(path, owner).ok()?;
        if let Some(state) = state.filter(|_| outdated.is_none()) {
            lock().insert(path.to_owned(), state);
        }
        outdated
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
        if let Some(reason) = self.unsupported(files) {
            for session in &mut sessions {
                session.flagged = Some(reason.clone());
            }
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

    /// Whose transcript is read.
    fn owner(&self) -> Owner {
        if self.agent.is_some() {
            Owner::Subagent
        } else {
            Owner::Session
        }
    }

    /// The records of other transcripts that tell of the Subagents this conversation started, in
    /// order: the first one of each agent of its Workflow runs, which no tool call started, and the
    /// notifications in the session's transcript that a Subagent's own Subagents ended.
    fn records_elsewhere(&self) -> Result<Vec<(Record, Option<&Agent>)>, ReaderError> {
        let mut records = Vec::new();
        let mut ids = BTreeSet::new();
        for agent in self.children() {
            if let Some(call) = &agent.meta.tool_use_id {
                ids.extend([call.as_str(), &agent.id]);
            } else if agent.run.is_some() {
                let path = &agent.path;
                let first = transcript::first(path).map_err(|source| io_error(path, source))?;
                records.extend(first.map(|first| (first, Some(agent))));
            }
        }
        if self.agent.is_some() && !ids.is_empty() {
            let path = &self.files.transcript;
            let endings =
                transcript::endings(path, &ids).map_err(|source| io_error(path, source))?;
            records.extend(endings.into_iter().map(|ending| (ending, None)));
        }
        records.sort_by_key(|(record, _)| record.order);
        Ok(records)
    }
}

impl ClaudeReader {
    fn read_target(
        &self,
        target: &Target,
        after: Option<&Anchor>,
        elsewhere: Vec<(Record, Option<&Agent>)>,
    ) -> Result<Vec<SessionEvent>, ReaderError> {
        let main = self.read_records(target)?;
        let rewound = transcript::rewound(&main);
        let taken_back = TakenBack::of(&main, &rewound);

        let mut elsewhere = elsewhere.into_iter().peekable();
        let mut sources = Vec::with_capacity(main.len());
        let source_of = |(record, starts): (Record, Option<_>)| Source {
            record,
            rewound: starts.is_some_and(|agent| taken_back.holds(agent)),
            starts,
        };
        for (record, rewound) in main.into_iter().zip(rewound) {
            while let Some(earlier) = elsewhere.next_if(|(other, starts)| {
                if starts.is_some() {
                    transcript::precedes(other.order, &record)
                } else {
                    other.order < record.order
                }
            }) {
                sources.push(source_of(earlier));
            }
            sources.push(Source {
                record,
                rewound,
                starts: None,
            });
        }
        sources.extend(elsewhere.map(source_of));

        let start = match after {
            Some(anchor) => {
                let found = (anchor.kind == AnchorKind::ClaudeUuid)
                    .then(|| start_after(&sources, &anchor.value))
                    .flatten();
                found.ok_or_else(|| ReaderError::AnchorNotFound(anchor.clone()))?
            }
            None => 0,
        };
        let scope = target.own().map(Agent::scope);
        Ok(events::map(&sources, start, scope, &target.files.agents))
    }
}

impl SessionReader for ClaudeReader {
    fn read(
        &self,
        session: &NativeSessionId,
        after: Option<&Anchor>,
    ) -> Result<Vec<SessionEvent>, ReaderError> {
        let target = self.find(session)?;
        let elsewhere = target.records_elsewhere()?;
        self.read_target(&target, after, elsewhere)
    }

    fn discover(&self) -> Result<Vec<DiscoveredSession>, ReaderError> {
        let live = store::live_sessions(&self.home);
        Ok(store::sessions(&self.home)?
            .into_iter()
            .flat_map(|files| self.describe(&files, &live))
            .collect())
    }
}

impl GrowthCheck for ClaudeReader {
    /// Looks at the end of the transcript, and reads the session only when there may be
    /// something after the anchor. Only that read, and the anchor's own record and anything
    /// written after it, tell that the session is of an unsupported version.
    fn has_grown(&self, session: &NativeSessionId, after: &Anchor) -> Result<bool, ReaderError> {
        let target = self.find(session)?;
        let path = target.transcript();
        let owner = target.owner();
        let not_found = || ReaderError::AnchorNotFound(after.clone());
        if after.kind != AnchorKind::ClaudeUuid || after.value.is_empty() {
            return Err(not_found());
        }
        let elsewhere = target.records_elsewhere()?;
        let found = transcript::find(path, &after.value).map_err(|err| io_error(path, err))?;
        let own = found.is_some().then_some(after.value.as_str());
        let found = found.as_ref().map(|record| (record, owner)).or_else(|| {
            elsewhere.iter().find_map(|(record, starts)| {
                let record_owner = if starts.is_some() {
                    Owner::Subagent
                } else {
                    Owner::Session
                };
                (record.anchor() == after.value).then_some((record, record_owner))
            })
        });
        let (anchored, anchored_owner) = found.ok_or_else(not_found)?;
        if let Some(detail) = transcript::outdated_record(&anchored.value, anchored_owner) {
            return Err(ReaderError::Flagged(FlagReason::Unsupported { detail }));
        }

        let since = millis(anchored.timestamp);
        let may_have = elsewhere
            .iter()
            .any(|(record, _)| record.anchor() != after.value && record.order >= since)
            || transcript::may_have_grown(path, owner, own, since)
                .map_err(|err| io_error(path, err))?;
        // Which records give events depends on what came before them, so reading decides.
        Ok(may_have
            && !self
                .read_target(&target, Some(after), elsewhere)?
                .is_empty())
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
