//! Continue after interruption: the agent goes on by itself with a Turn that was cut off, because the
//! holder was lost or Steady had to stop it, or after its process ended with Subagents in the
//! background. It is told to in a [message from Stead](crate::threads::stead_messages), which starts the next process.

use stead_protocol::Timestamp;
use stead_protocol::thread_log::{
    HandoffReason, ItemId, ItemKind, SteadReason, SteadReasonKind, ThreadId,
};

use crate::attachments;
use crate::database::stead_messages as db_stead_messages;
use crate::database::{WriteTx, harness_sessions, projects, thread_log, thread_queue, threads};
use crate::handoff;
use crate::profile::Profiles;
use crate::threads::stead_messages::SteadMessage;

/// How often in a row an agent goes on by itself, so that one whose holder is lost every time
/// doesn't start over forever. A completed Turn starts the count over, unless it is one that the agent
/// went on with and leaves work running that would have it go on again.
const MAX_IN_A_ROW: u32 = 3;

/// What the agent is told.
const CONTINUE: &str = "Continue where you left off";
/// Comes before a message that the last process was given and never took.
const UNREAD: &str = "You may not have read this message from the user:";

/// Has a Thread's agent go on with the Turn that was just cut off (or with lost Background work
/// that counts as an interrupted Turn), unless the settings say not to, the Thread is archived,
/// the queue is held, or it has gone on too often. Returns whether recovery will resume the
/// Thread. What the user queued goes first.
///
/// A queue that is held stays so, and the agent doesn't go on: the user stopped the Thread, or it
/// ran into a usage limit.
///
/// The agent is also given the messages that [ended](crate::mapper::MappingState::given_up) with
/// the process, unless a digest has them.
///
/// The end of the process must be settled, with the mapper's state saved. This queues the Stead
/// message without advancing the queue, so the caller can attach any `LostBackgroundWork` note
/// before advancing once.
pub(super) fn go_on(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    given_up: &[ItemId],
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    let recoveries = threads::recoveries(tx, thread_id)?;
    if !is_wanted(tx, thread_id, profiles)?
        || threads::is_archived(tx, thread_id)?
        || thread_queue::get(tx, thread_id)?.held
        || recoveries >= MAX_IN_A_ROW
    {
        tracing::info!(%thread_id, recoveries, "leaving an interrupted Turn alone");
        return Ok(false);
    }
    threads::set_recoveries(tx, thread_id, recoveries + 1)?;
    let session = harness_sessions::current(tx, thread_id)?;
    if !session.resumable && !handoff::is_due(&session) {
        // The Harness kept nothing of the Turn, so the next process would know nothing of it.
        handoff::start_session(tx, thread_id, HandoffReason::Recovery, now)?;
    }
    tracing::info!(%thread_id, recoveries, "going on with an interrupted Turn");
    let waiting = db_stead_messages::waiting(tx, thread_id)?;
    let mut reasons = waiting.iter().flat_map(|message| &message.reasons);
    let mut parts = Vec::new();
    // Otherwise, the Turn that was cut off was for a message that the user had queued before that.
    if !reasons.any(|reason| reason.kind == SteadReasonKind::InterruptedTurn) {
        parts.push(CONTINUE.to_owned());
    }
    if !handoff::is_due(&harness_sessions::current(tx, thread_id)?) {
        for item_id in given_up {
            if let Some(ItemKind::UserMessage {
                text,
                attachments: files,
                sender: None,
                ..
            }) = thread_log::item(tx, thread_id, item_id)?.map(|item| item.kind)
            {
                let mut part = format!("{UNREAD}\n\n{text}");
                for path in attachments::paths(tx, &files)? {
                    part.push_str(&format!("\nAttached: {}", path.display()));
                }
                parts.push(part);
            }
        }
    }
    if parts.is_empty() {
        return Ok(true);
    }
    let message = SteadMessage {
        reasons: vec![SteadReason {
            kind: SteadReasonKind::InterruptedTurn,
            threads: Vec::new(),
        }],
        text: parts.join("\n\n"),
    };
    db_stead_messages::add(tx, thread_id, &message)?;
    Ok(true)
}

/// What `threads.continue_after_interruption` says for a Thread, whose Project can override it.
fn is_wanted(
    tx: &WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
) -> rusqlite::Result<bool> {
    let project_id = threads::get(tx, thread_id)?.and_then(|thread| thread.project_id);
    let project = match project_id {
        Some(project_id) => projects::get(tx, &project_id)?,
        None => None,
    };
    let settings = profiles.threads_for(project.as_ref().map(|project| project.path.as_str()));
    Ok(settings.continue_after_interruption)
}
