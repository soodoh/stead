//! What Migration learns about a Gemini home's sessions.
//!
//! Gemini CLI records no Forks, so no session has a Fork origin.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::time::{Duration, SystemTime};

use serde_json::Value;

use super::chat::{self, Chat, ChatFile, Project, Session, timestamp};
use super::events;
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
    /// The directory under `chats/` that holds it, for a Subagent's log.
    parent_dir: Option<&'a str>,
}

pub(super) fn sessions(projects: &[Project], now: SystemTime) -> Vec<DiscoveredSession> {
    let mut sessions: BTreeMap<&str, Found<'_>> = BTreeMap::new();
    // The session whose call names each Subagent.
    let mut spawners: HashMap<String, &str> = HashMap::new();
    // The Subagents that a rewind took back.
    let mut taken_back: Vec<String> = Vec::new();
    for (id, session) in chat::sessions(projects) {
        let chat = session.chat.as_ref().ok();
        if let Some(chat) = chat {
            spawners.extend(chat.subagents().map(|agent| (agent.to_owned(), id)));
            taken_back.extend(chat.taken_back().map(str::to_owned));
        }
        let mut discovered = describe(id, &session);
        discovered.being_written = session
            .copies
            .iter()
            .any(|file| is_being_written(file, chat, now));
        let parent_dir = session.file.parent_dir.as_deref();
        sessions.insert(
            id,
            Found {
                discovered,
                parent_dir,
            },
        );
    }

    // The conversation no longer holds them, nor what they started.
    while let Some(agent) = taken_back.pop() {
        if sessions.remove(agent.as_str()).is_some() {
            let started = spawners.iter().filter(|(_, by)| **by == agent);
            taken_back.extend(started.map(|(started, _)| started.clone()));
        }
    }

    // The session that each directory of Subagents' logs is named after.
    let owners: HashMap<String, &str> = sessions
        .iter()
        .filter(|(_, session)| session.parent_dir.is_none())
        .map(|(&id, _)| (events::dir_name(id), id))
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
    discovered.created_at = chat.metadata.get("startTime").and_then(timestamp);
    discovered.updated_at = chat.updated_at();
    discovered
}

fn is_being_written(file: &ChatFile, chat: Option<&Chat>, now: SystemTime) -> bool {
    let Ok(modified) = fs::metadata(&file.path).and_then(|metadata| metadata.modified()) else {
        return false;
    };
    // A time in the future, from a clock that was set back, counts as just now.
    let age = now.duration_since(modified).unwrap_or_default();
    age < JUST_WRITTEN || (age < MID_TURN && chat.is_some_and(is_mid_turn))
}

/// Whether the log ends waiting for the model or for a tool.
fn is_mid_turn(chat: &Chat) -> bool {
    let last = chat
        .messages()
        .rev()
        .find(|message| message["type"] == "user" || message["type"] == "gemini");
    last.is_some_and(|message| {
        message["type"] == "user"
            || message["toolCalls"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|call| {
                    !matches!(
                        call["status"].as_str(),
                        Some("success" | "error" | "cancelled")
                    )
                })
    })
}
