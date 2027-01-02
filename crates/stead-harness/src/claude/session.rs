//! The Harness session's title, and moving to a new one.
//!
//! `/clear` discards the conversation. Claude says so with `conversation_reset`, and names the
//! new session on the `init` that follows. The reset's own `new_conversation_id` is not it.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::{ClaudeAdapter, wire};
use crate::adapter::AdapterOutput;
use crate::command::CommandId;
use crate::event::{Anchor, AnchorKind, EventKind, NativeSessionId, NoticeLevel, SwitchCause};

/// What a Fresh session sends.
const CLEAR: &str = "/clear";

/// A Rewind cut waiting to be settled in Claude's stored transcript.
///
/// Claude rewinds by launching again with `--resume <session> --resume-session-at <anchor>`,
/// and writes nothing to its transcript until a prompt starts a Turn. Keeping the cut in
/// serialized state ensures a restart before that Turn still launches at `anchor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PendingRewind {
    anchor: Anchor,
    /// Whether the current process holds pre-rewind history and must exit so the next process
    /// launches at `anchor`. `false` once this process was itself launched at `anchor`.
    #[serde(default)]
    needs_restart: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Identity {
    /// The title as last reported.
    title: Option<String>,
    /// The uuids of `/clear` prompts that pending Fresh session commands sent.
    fresh_prompts: BTreeSet<String>,
    /// The uuid of such a prompt whose reset has come. Its echo and its empty `result` are still to
    /// come, and are no Turn of the user's.
    clearing: Option<String>,
    /// Why the next `init` names another session, once the conversation was discarded.
    switching: Option<SwitchCause>,
    /// The parent session this process forks from, cleared once `SessionSwitched` is emitted.
    fork_origin: Option<NativeSessionId>,
    /// A Rewind cut waiting for restart or for the resumed process to persist a new Turn.
    pending_rewind: Option<PendingRewind>,
    /// Set if a session switch cancelled a staged Rewind while commands were already held, so the
    /// process still exits once idle and Steady hands those commands to the next process.
    restart_for_held: bool,
    /// Whether [`AdapterOutput::RequestExit`] has already been emitted for this process.
    exit_requested: bool,
}

impl Identity {
    pub(super) fn set_fork_origin(&mut self, parent: NativeSessionId) {
        self.fork_origin = Some(parent);
    }

    pub(super) fn fork_origin(&self) -> Option<&NativeSessionId> {
        self.fork_origin.as_ref()
    }

    pub(super) fn take_fork_origin(&mut self) -> Option<NativeSessionId> {
        self.fork_origin.take()
    }

    pub(super) fn set_pending_rewind(&mut self, anchor: Anchor) {
        self.pending_rewind = Some(PendingRewind {
            anchor,
            needs_restart: false,
        });
    }

    pub(super) fn pending_rewind(&self) -> Option<&Anchor> {
        self.pending_rewind.as_ref().map(|cut| &cut.anchor)
    }

    fn has_staged_rewind(&self) -> bool {
        self.pending_rewind
            .as_ref()
            .is_some_and(|cut| cut.needs_restart)
    }

    pub(super) fn needs_rewind_restart(&self) -> bool {
        self.has_staged_rewind() || self.restart_for_held || self.exit_requested
    }

    pub(super) fn exit_requested(&self) -> bool {
        self.exit_requested
    }

    /// Clears a pending Rewind once a resumed process launched at the cut has persisted a Turn.
    pub(super) fn settle_rewind(&mut self) {
        if self
            .pending_rewind
            .as_ref()
            .is_some_and(|cut| !cut.needs_restart)
        {
            self.pending_rewind = None;
        }
    }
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
        self.identity.clearing = prompt.filter(|_| ours).map(str::to_owned);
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

    /// Whether the echo of the message `uuid` is of the prompt that started a Fresh session. That of
    /// any other message says that Claude is done with it.
    pub(super) fn is_clearing_echo(&mut self, uuid: Option<&str>) -> bool {
        let is_clearing = uuid.is_some() && self.identity.clearing.as_deref() == uuid;
        if !is_clearing {
            self.identity.clearing = None;
        }
        is_clearing
    }

    /// Whether the `result` that has come ends the prompt that started a Fresh session.
    pub(super) fn ends_clearing(&mut self) -> bool {
        let Some(uuid) = self.identity.clearing.take() else {
            return false;
        };
        if self.turn_active {
            return false;
        }
        self.settle_read_message(&uuid);
        true
    }

    /// Follows Claude to the session an `init` names, after a reset. Returns whether that cancelled
    /// a staged Rewind with no command held for it, so the deferred commands are due once the
    /// `init` has been read.
    #[must_use]
    pub(super) fn follow_session(&mut self, session_id: Option<String>) -> bool {
        let Some(to) = session_id.map(NativeSessionId::new) else {
            return false;
        };
        if to == self.session_id {
            return false;
        }
        if let Some(cause) = self.identity.switching.take() {
            let from = std::mem::replace(&mut self.session_id, to.clone());
            let staged_rewind = self.identity.has_staged_rewind();
            if staged_rewind {
                self.identity.pending_rewind = None;
                self.emit_notice(
                    NoticeLevel::Warning,
                    "Skipped the pending Rewind because Claude switched to a new session."
                        .to_owned(),
                );
            } else {
                self.identity.settle_rewind();
            }
            self.emit(None, None, EventKind::SessionSwitched { from, to, cause });
            if staged_rewind {
                if self.held_commands.is_empty() {
                    return true;
                }
                self.identity.restart_for_held = true;
                self.maybe_request_rewind_exit();
            }
        }
        false
    }

    /// Stages a native Rewind to `anchor` and asks the process to exit once idle so the next
    /// process launches with `--resume-session-at`.
    pub(super) fn rewind_to(&mut self, anchor: Anchor) -> Result<(), String> {
        if anchor.kind != AnchorKind::ClaudeUuid {
            return Err(format!(
                "Claude cannot rewind to a {:?} anchor.",
                anchor.kind
            ));
        }
        if anchor.value.is_empty() {
            return Err("Claude rewind anchor must not be empty.".to_owned());
        }
        let idle = !self.turn_in_progress();
        if idle
            && !self.identity.needs_rewind_restart()
            && self
                .identity
                .pending_rewind
                .as_ref()
                .is_some_and(|cut| !cut.needs_restart && cut.anchor == anchor)
        {
            return Ok(());
        }
        self.identity.restart_for_held = false;
        self.identity.pending_rewind = Some(PendingRewind {
            anchor,
            needs_restart: true,
        });
        self.maybe_request_rewind_exit();
        Ok(())
    }

    /// Emits [`AdapterOutput::RequestExit`] once the process is idle and a Rewind restart (or
    /// held-command flush after a cancelled Rewind) is still waiting to be requested.
    pub(super) fn maybe_request_rewind_exit(&mut self) {
        if self.identity.exit_requested || self.turn_in_progress() {
            return;
        }
        let reason = if let Some(cut) = self
            .identity
            .pending_rewind
            .as_ref()
            .filter(|cut| cut.needs_restart)
        {
            format!("rewinding Claude session to {}", cut.anchor.value)
        } else if self.identity.restart_for_held {
            "restarting Claude to deliver commands held during a cancelled Rewind".to_owned()
        } else {
            return;
        };
        self.identity.exit_requested = true;
        self.outputs
            .push_back(AdapterOutput::request_exit(reason, false));
    }
}
