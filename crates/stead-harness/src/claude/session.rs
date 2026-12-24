//! The Harness session's title, and moving to a new one.
//!
//! `/clear` discards the conversation. Claude says so with `conversation_reset`, and names the
//! new session on the `init` that follows. The reset's own `new_conversation_id` is not it.

use serde::{Deserialize, Serialize};

use super::{ClaudeAdapter, wire};
use crate::command::CommandId;
use crate::event::{EventKind, NativeSessionId, SwitchCause};

/// What a Fresh session sends.
const CLEAR: &str = "/clear";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Identity {
    /// The title as last reported.
    title: Option<String>,
    /// The uuid of the `/clear` that a Fresh session command sent.
    fresh_prompt: Option<String>,
    /// Why the next `init` names another session, once the conversation was discarded.
    switching: Option<SwitchCause>,
}

impl ClaudeAdapter {
    pub(super) fn report_title(&mut self, title: String) {
        if self.identity.title.as_ref() != Some(&title) {
            self.identity.title = Some(title.clone());
            self.emit(None, None, EventKind::TitleChanged { title });
        }
    }

    /// The bytes that start a Fresh session, once the running Turn ends.
    pub(super) fn fresh_session(&mut self, command_id: &CommandId) -> Vec<u8> {
        self.identity.fresh_prompt = Some(wire::prompt_uuid(command_id));
        self.text_prompt(command_id, CLEAR.to_owned())
    }

    /// Claude discarded the conversation, for the user message `prompt` if one asked for it.
    pub(super) fn reset_conversation(&mut self, prompt: Option<&str>) {
        let ours = prompt.is_some() && prompt == self.identity.fresh_prompt.as_deref();
        self.identity.fresh_prompt = None;
        self.identity.switching = Some(if ours {
            SwitchCause::FreshSession
        } else {
            SwitchCause::Harness
        });
        // Claude gives the new session its title again.
        self.identity.title = None;
        self.restart_usage();
        self.clear_todos();
    }

    /// Follows Claude to the session an `init` names, after a reset.
    pub(super) fn follow_session(&mut self, session_id: Option<String>) {
        let Some(to) = session_id.map(NativeSessionId::new) else {
            return;
        };
        if to == self.session_id {
            return;
        }
        if let Some(cause) = self.identity.switching.take() {
            let from = std::mem::replace(&mut self.session_id, to.clone());
            self.emit(None, None, EventKind::SessionSwitched { from, to, cause });
        }
    }
}
