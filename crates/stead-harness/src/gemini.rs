//! The reader of Gemini CLI's sessions, which serves Migration.
//!
//! A Gemini home is what Gemini CLI gets as `GEMINI_CLI_HOME`: the directory that holds
//! `.gemini`. Each project has a directory under `.gemini/tmp/` (`.cache/.gemini/tmp/` under
//! the macOS sandbox), named after it or, by older versions, after a hash of its path, with:
//!
//! - `.project_root`, the project's path, which the hashed directories lack;
//! - `chats/session-<time>-<id>.jsonl`, one log per session, or `.json` with the whole
//!   session, as older versions wrote it;
//! - `chats/<session id>/<agent id>.jsonl`, the logs of the Subagents that the session ran.
//!
//! The files are only ever read.
//!
//! Gemini CLI compresses a long history into a summary and removes what it summarized. The
//! reader keeps the conversation and leaves the summary out.

mod chat;
mod discovery;
mod events;
mod tools;

use std::path::PathBuf;
use std::time::SystemTime;

use self::chat::Project;
use crate::event::{Anchor, AnchorKind, NativeSessionId};
use crate::reader::{DiscoveredSession, ReaderError, SessionEvent, SessionReader};

/// Reads the sessions of one Gemini home.
#[derive(Debug, Clone)]
pub struct GeminiReader {
    home: PathBuf,
}

impl GeminiReader {
    /// Creates a reader of the sessions in `home`, the directory Gemini CLI gets as
    /// `GEMINI_CLI_HOME`, which holds `.gemini`.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }

    /// The home Gemini CLI uses when a profile sets none: `$GEMINI_CLI_HOME`, or else the
    /// user's home directory.
    pub fn default_home() -> Option<PathBuf> {
        std::env::var_os("GEMINI_CLI_HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .or_else(std::env::home_dir)
    }

    fn projects(&self) -> Result<Vec<Project>, ReaderError> {
        let mut projects = Vec::new();
        // Under the macOS sandbox, Gemini CLI keeps its sessions below `.cache`.
        for dir in [".gemini/tmp", ".cache/.gemini/tmp"] {
            projects.extend(chat::projects(&self.home.join(dir))?);
        }
        Ok(projects)
    }
}

impl SessionReader for GeminiReader {
    fn read(
        &self,
        session: &NativeSessionId,
        after: Option<&Anchor>,
    ) -> Result<Vec<SessionEvent>, ReaderError> {
        let projects = self.projects()?;
        let found = chat::find(&projects, session)?;
        let mut events = events::map(found.project, found.file, &found.chat?);
        if let Some(anchor) = after {
            // Several events share a record's anchor, so the last of them counts.
            let last = events
                .iter()
                .rposition(|event| event.event.anchor.as_ref() == Some(anchor))
                .filter(|_| anchor.kind == AnchorKind::GeminiMessageId)
                .ok_or_else(|| ReaderError::AnchorNotFound(anchor.clone()))?;
            events.drain(..=last);
        }
        Ok(events)
    }

    fn discover(&self) -> Result<Vec<DiscoveredSession>, ReaderError> {
        Ok(discovery::sessions(&self.projects()?, SystemTime::now()))
    }
}
