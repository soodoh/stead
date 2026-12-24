//! The Harness session's title, and moving to a new one.
//!
//! `/clear` discards the conversation. Claude says so with `conversation_reset`, and names the
//! new session on the `init` that follows. The reset's own `new_conversation_id` is not it.

use std::collections::BTreeSet;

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
    /// The uuids of `/clear` prompts that pending Fresh session commands sent.
    fresh_prompts: BTreeSet<String>,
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
        self.identity
            .fresh_prompts
            .insert(wire::prompt_uuid(command_id));
        self.text_prompt(command_id, CLEAR.to_owned())
    }

    /// Claude dropped the message `uuid` unread, so no reset comes for it.
    pub(super) fn forget_fresh_session(&mut self, uuid: &str) {
        self.identity.fresh_prompts.remove(uuid);
    }

    /// Claude discarded the conversation, for the user message `prompt` if one asked for it.
    pub(super) fn reset_conversation(&mut self, prompt: Option<&str>) {
        let ours = prompt.is_some_and(|uuid| self.identity.fresh_prompts.remove(uuid));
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
