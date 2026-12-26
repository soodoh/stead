//! The reader of Gemini CLI's sessions, which serves Migration.
//!
//! **Supported versions:** Gemini CLI 0.65.0 and newer. Older ones log rewinds, compressions and
//! tool calls in other ways, so a session that one of them wrote is flagged as unsupported, with
//! its Subagents, and never read. What tells is its form: a whole session in one `.json` file, or
//! a list of `messages` in the log. It counts wherever it is found, also when a newer version went
//! on with the session. A log that has neither says nothing about its version and is read.
//!
//! A Gemini home is what Gemini CLI gets as `GEMINI_CLI_HOME`: the directory that holds
//! `.gemini`. Each project has a directory under `.gemini/tmp/` (`.cache/.gemini/tmp/` under
//! the macOS sandbox), with:
//!
//! - `.project_root`, the project's path;
//! - `chats/session-<time>-<id>.jsonl`, one log per session;
//! - `chats/<session id>/<agent id>.jsonl`, the logs of the Subagents that the session ran.
//!
//! The files are only ever read.
//!
//! - **What Gemini CLI took back** is left out: what the user rewound, a request that failed or
//!   that the user stopped with everything it had led to, and a reply whose calls the user all
//!   declined. It still tells how the Turn before it ended.
//! - **What Gemini CLI makes of its history** is left out, and what was said stays as it was logged
//!   first: when it compresses the history into a summary, shortens what tools returned, merges
//!   messages, or leaves some out as it resumes the session. Its experimental context management,
//!   which is off by default, isn't followed, so what that writes into the history can be told.
//! - **A checkpoint** that the user loads replaces the conversation, so what isn't in it counts as
//!   taken back.
//! - **A hook that clears the context** makes Gemini CLI start another log of the session. All of
//!   them are read as one.
//! - **Subagents** are sessions of their own. Reading one gives its task and conversation, with
//!   its session id as the scope and no Turns. Reading the session that started it tells only
//!   that it started and finished. A call that was cut short doesn't name its Subagent, which
//!   is then told where it started. A Subagent whose call was taken back is neither told nor
//!   listed, and neither is what it started. One that no call names was taken back when it
//!   started between what was taken back and what came after that.
//! - **A Turn** ends when the model answers without calling a tool, when a request fails, or
//!   when Gemini CLI stops, for example because the user cancelled. One that was cut short ends
//!   as interrupted at the next prompt. Until then it stays open, as while Gemini CLI is working.
//! - **A slash command** can call a tool and show notices and errors, which Gemini CLI logs like
//!   the model's calls and its own errors. That leaves the Turn as it ended, and starts none. A
//!   skill belongs to the Turn of the prompt that follows it.
//! - A shell command that the user ran with `!` is left out.

mod chat;
mod discovery;
mod events;
mod replay;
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
