//! What Migration learns about a Gemini home's sessions.
//!
//! Gemini CLI records no Forks, so no session has a Fork origin.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::time::{Duration, SystemTime};

use serde_json::Value;

use super::chat::{self, ChatFile, Lineage, Project, Session};
use super::events;
use super::replay::Chat;
use crate::event::{NativeSessionId, SubagentScope};
use crate::reader::{DiscoveredSession, FlagReason, ParentLink, ReaderError};

/// How long after its last write a session still counts as being written. Gemini CLI takes no
/// lock and closes its log after each record, so the time of the last write is all there is.
const JUST_WRITTEN: Duration = Duration::from_secs(60);

/// The same for a session whose Turn isn't over, which can be silent for as long as a model
/// or a tool takes.
const MID_TURN: Duration = Duration::from_secs(60 * 60);

/// One session, and what links it to others.
struct Found<'a> {
    discovered: DiscoveredSession,
    lineage: Lineage,
    /// The directory under `chats/` that holds it, for a Subagent's log.
    parent_dir: Option<&'a str>,
    is_loaded_checkpoint: bool,
}

pub(super) fn sessions(projects: &[Project], now: SystemTime) -> Vec<DiscoveredSession> {
    let mut sessions: BTreeMap<&str, Found<'_>> = BTreeMap::new();
    for (id, session) in chat::sessions(projects) {
        let mut discovered = describe(id, &session);
        discovered.being_written = session
            .copies
            .iter()
            .any(|file| is_being_written(file, &session, now));
        let found = Found {
            discovered,
            lineage: session.chat.as_ref().map(Chat::lineage).unwrap_or_default(),
            parent_dir: session.file.parent_dir.as_deref(),
            is_loaded_checkpoint: chat::is_loaded_checkpoint(&session.chat),
        };
        sessions.insert(id, found);
    }

    // The session that each directory of Subagents' logs is named after.
    let owners: HashMap<String, &str> = sessions
        .iter()
        .filter(|(_, session)| session.parent_dir.is_none())
        .map(|(&id, _)| (events::dir_name(id), id))
        .collect();
    for id in taken_back(&sessions, &owners) {
        sessions.remove(id);
    }
    flag_subagents_of_loaded_checkpoints(&mut sessions, &owners);
    // The session whose call names each Subagent.
    let spawners: HashMap<String, &str> = sessions
        .iter()
        .flat_map(|(&id, session)| {
            let named = session.lineage.named.iter();
            named.map(move |agent| (agent.clone(), id))
        })
        .collect();
    // The directories in which a Subagent is at work.
    let mut busy = Vec::new();
    for (&id, session) in &mut sessions {
        let Some(dir) = session.parent_dir else {
            continue;
        };
        if session.discovered.being_written {
            busy.push(dir);
        }
        let parent = spawners
            .get(id)
            .or_else(|| owners.get(dir))
            .map_or(dir, |parent| *parent);
        session.discovered.parent = Some(ParentLink {
            session_id: NativeSessionId::new(parent),
            subagent: Some(SubagentScope::new(id)),
        });
    }
    // A session waits without writing while its Subagents work.
    for dir in busy {
        if let Some(owner) = owners.get(dir).and_then(|owner| sessions.get_mut(owner)) {
            owner.discovered.being_written = true;
        }
    }
    sessions
        .into_values()
        .map(|found| found.discovered)
        .collect()
}

/// Flags the Subagents of each main session that a checkpoint was loaded into, as
/// [`chat::find`] does where one of them is read.
fn flag_subagents_of_loaded_checkpoints(
    sessions: &mut BTreeMap<&str, Found<'_>>,
    owners: &HashMap<String, &str>,
) {
    let dirs: Vec<&str> = owners
        .iter()
        .filter(|(_, owner)| {
            sessions
                .get(*owner)
                .is_some_and(|it| it.is_loaded_checkpoint)
        })
        .map(|(dir, _)| dir.as_str())
        .collect();
    for session in sessions.values_mut() {
        if session.parent_dir.is_some_and(|dir| dirs.contains(&dir)) {
            let discovered = &mut session.discovered;
            discovered.flagged = Some(chat::loaded_checkpoint());
            discovered.title = None;
            discovered.created_at = None;
            discovered.updated_at = None;
        }
    }
}

/// The Subagents that Gemini CLI took back.
fn taken_back<'a>(
    sessions: &BTreeMap<&'a str, Found<'_>>,
    owners: &HashMap<String, &str>,
) -> Vec<&'a str> {
    let mut dirs: BTreeMap<&str, HashMap<&'a str, &Lineage>> = BTreeMap::new();
    for (&id, session) in sessions {
        if let Some(dir) = session.parent_dir {
            dirs.entry(dir).or_default().insert(id, &session.lineage);
        }
    }
    let gone = dirs.into_iter().flat_map(|(dir, logs)| {
        let owner = owners.get(dir).and_then(|owner| sessions.get(owner));
        let unknown = Lineage::default();
        chat::taken_back(owner.map_or(&unknown, |owner| &owner.lineage), &logs)
    });
    gone.collect()
}

fn describe(id: &str, session: &Session<'_>) -> DiscoveredSession {
    let mut discovered = DiscoveredSession::new(NativeSessionId::new(id));
    discovered.cwd = session.root.map(ToOwned::to_owned);
    let chat = match &session.chat {
        Ok(chat) => chat,
        Err(error) => {
            discovered.flagged = Some(match error {
                ReaderError::Flagged(reason) => reason.clone(),
                error => FlagReason::Undecodable {
                    detail: error.to_string(),
                },
            });
            return discovered;
        }
    };
    // A Subagent's summary is the result it reported, which is no title.
    if session.file.parent_dir.is_none() {
        discovered.title = chat
            .metadata
            .get("summary")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned);
    }
    discovered.created_at = chat.started_at();
    discovered.updated_at = chat.updated_at();
    discovered
}

fn is_being_written(file: &ChatFile, session: &Session<'_>, now: SystemTime) -> bool {
    let Ok(modified) = fs::metadata(&file.path).and_then(|metadata| metadata.modified()) else {
        return false;
    };
    // A time in the future, from a clock that was set back, counts as just now.
    let age = now.duration_since(modified).unwrap_or_default();
    age < JUST_WRITTEN || (age < MID_TURN && is_mid_turn(session))
}

/// Whether the log ends waiting for the model or for a tool.
fn is_mid_turn(session: &Session<'_>) -> bool {
    let Ok(chat) = &session.chat else {
        return false;
    };
    if session.file.parent_dir.is_none() {
        return events::has_open_turn(session.project, session.file, chat);
    }
    // A Subagent has no Turns.
    let last = chat
        .messages()
        .rev()
        .find(|message| message["type"] == "user" || message["type"] == "gemini");
    last.is_some_and(|message| {
        let mut calls = message["toolCalls"].as_array().into_iter().flatten();
        message["type"] == "user" || calls.any(|call| !events::is_finished(call))
    })
}
