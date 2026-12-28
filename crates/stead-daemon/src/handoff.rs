//! Handoffs: starting a Thread's next Harness session when its current one can't be continued.
//!
//! Everything that needs a Handoff comes through [`start_session`]. The session keeps that it
//! [started](SessionStart::Handoff) with one, and why. The agent gets the [`digest`] of the Thread
//! log with the message that starts the session's first Turn. Until the Harness has something to
//! resume, every process begins another native session, so the digest [is given](add_digest) again.

pub mod digest;

use rusqlite::Connection;
use stead_harness::{Command, CommandBody, ContentBlock};
use stead_protocol::Timestamp;
use stead_protocol::thread_log::{HandoffReason, ItemKind, ThreadId};

use self::digest::Digest;
use crate::database::harness_sessions::{self, HarnessSession, SessionStart};
use crate::database::{WriteTx, thread_log, threads};
use crate::threads::add_item;

/// Starts a Thread's next Harness session with a Handoff, and records that in the Thread log. The
/// process of its current one must have ended.
pub fn start_session(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    reason: HandoffReason,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let from = harness_sessions::mapping(tx, thread_id)?.session_index();
    harness_sessions::begin(tx, thread_id, SessionStart::Handoff { reason }, now)?;
    let to = harness_sessions::mapping(tx, thread_id)?.session_index();
    let digest = digest_of(tx, thread_id)?;
    let handoff = ItemKind::Handoff {
        from_session_index: Some(from),
        to_session_index: to,
        reason,
        digest_tokens: digest.map_or(0, |digest| digest.tokens),
    };
    add_item(tx, thread_id, to, handoff, now)?;
    Ok(())
}

/// Starts the Harness session that a Thread was to get once the process of its current one had
/// ended, if any.
pub fn start_next_session(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let Some(start) = threads::next_session(tx, thread_id)? else {
        return Ok(());
    };
    threads::set_next_session(tx, thread_id, None)?;
    match start {
        SessionStart::Handoff { reason } => start_session(tx, thread_id, reason, now),
        start => harness_sessions::begin(tx, thread_id, start, now),
    }
}

/// Whether the agent is still to be given the digest that `session` started with.
pub fn is_due(session: &HarnessSession) -> bool {
    matches!(session.start, Some(SessionStart::Handoff { .. })) && !session.resumable
}

/// Puts the digest in front of the first prompt among `commands`, if it [is due](is_due). It has a
/// block of its own there.
pub fn add_digest(
    connection: &Connection,
    thread_id: &ThreadId,
    commands: &mut [Command],
) -> rusqlite::Result<()> {
    let mut prompts = commands.iter_mut().filter_map(|it| match &mut it.body {
        CommandBody::Prompt { content } => Some(content),
        _ => None,
    });
    let Some(content) = prompts.next() else {
        return Ok(());
    };
    // A prompt that the Harness refused comes back with the digest it had.
    if let [ContentBlock::Text { text }, _, ..] = content.as_slice()
        && digest::is_digest(text)
    {
        content.remove(0);
    }
    if is_due(&harness_sessions::current(connection, thread_id)?)
        && let Some(Digest { text, .. }) = digest_of(connection, thread_id)?
    {
        content.insert(0, ContentBlock::text(text));
    }
    Ok(())
}

/// The digest for a Thread's current Harness session, unless there is nothing to tell. It goes back
/// to the last session that started without a Handoff, such as a Fresh one, since the agent is to
/// know nothing from before that. The messages that still wait aren't in it.
fn digest_of(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<Option<Digest>> {
    let Some((_, items)) = thread_log::snapshot(connection, thread_id)? else {
        return Ok(None);
    };
    let mapping = harness_sessions::mapping(connection, thread_id)?;
    let since = harness_sessions::last_without_handoff(connection, thread_id)?;
    let known = items.as_slice().iter().filter(|item| {
        item.session_index >= since && !mapping.accepted_items().any(|waiting| *waiting == item.id)
    });
    Ok(digest::build(known, digest::BUDGET))
}
