//! Conversation Rewind: takes a Thread's conversation back to an earlier item without deleting
//! history from its log.
//!
//! Writes an [`ItemKind::Rewind`] marker and one [`Patch::MarkRewound`] for every kept item after
//! the target (never overwriting earlier `rewound_by` ids and never marking the marker itself).
//! Then rewinds the Harness natively via `rewind_to(anchor)` (or Claude's `pending_rewind`) when
//! supported, or falls back to a [`HandoffReason::Rewind`] Handoff of the kept log otherwise.

use stead_harness::catalogue::Protocol;
use stead_harness::{Anchor, AnchorKind, Capability, Command, CommandBody};
use stead_protocol::Timestamp;
use stead_protocol::request::{ErrorCode, Outcome, ResponseBody, RewindMode};
use stead_protocol::thread::{Thread, ThreadState};
use stead_protocol::thread_log::{
    EntryBody, HandoffReason, Item, ItemId, ItemKind, Patch, RewindId, ThreadId,
};

use super::fork::resolve_anchor;
use super::stead_messages::forget_interrupted_turn;
use super::{add_item, fresh_command_id, fresh_id, index, leave_session, refuse, unknown_thread};
use crate::database::harness_sessions::{self, HarnessSession, SessionStart};
use crate::database::thread_log::{self, NewEntry};
use crate::database::{WriteTx, outbox, threads};
use crate::harnesses::adapter::{self, HarnessAdapter};
use crate::harnesses::can_resume;
use crate::mapper::MappingState;
use crate::profile::Profiles;

/// Answers a `thread_rewind` request.
pub fn rewind(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    target_item_id: &ItemId,
    mode: RewindMode,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if mode != RewindMode::ConversationOnly {
        return Ok(refuse(
            ErrorCode::UnsupportedOption,
            "this Steady only supports conversation_only rewind",
        ));
    }
    let Some(thread) = threads::get(tx, thread_id)? else {
        return Ok(unknown_thread());
    };
    let mapping = harness_sessions::mapping(tx, thread_id)?;
    if mapping.is_working() || mapping.has_open_requests() {
        return Ok(refuse(
            ErrorCode::ThreadWorking,
            "the Thread is working; interrupt it or wait for it first",
        ));
    }
    let Some((_, items)) = thread_log::snapshot(tx, thread_id)? else {
        return Ok(unknown_thread());
    };
    let slice = items.as_slice();
    let Some(target_pos) = slice.iter().position(|item| item.id == *target_item_id) else {
        return Ok(refuse(
            ErrorCode::UnknownItem,
            "there is no such item in the Thread log",
        ));
    };
    let target = &slice[target_pos];
    if target.rewound_by.is_some() {
        return Ok(refuse(
            ErrorCode::InvalidItem,
            "cannot rewind to a rewound item",
        ));
    }
    if target.scope.is_some() {
        return Ok(refuse(
            ErrorCode::InvalidItem,
            "cannot rewind to a Subagent item",
        ));
    }

    harness_sessions::update_mapping(tx, thread_id, MappingState::clear_sticky_state)?;
    threads::set_state(tx, thread_id, ThreadState::Idle)?;
    threads::set_resets_at(tx, thread_id, None)?;
    threads::touch_activity(tx, thread_id, now)?;
    forget_interrupted_turn(tx, thread_id)?;

    let current_session = harness_sessions::current(tx, thread_id)?;
    let next_session = threads::next_session(tx, thread_id)?;
    let rewind_id = RewindId::new(fresh_id(now)?.to_string());
    let to_mark: Vec<ItemId> = slice[target_pos + 1..]
        .iter()
        .filter(|item| item.rewound_by.is_none())
        .map(|item| item.id.clone())
        .collect();

    add_item(
        tx,
        thread_id,
        current_session.index,
        ItemKind::Rewind {
            rewind_id: rewind_id.clone(),
            target_item_id: target_item_id.clone(),
        },
        now,
    )?;
    for item_id in &to_mark {
        thread_log::append(
            tx,
            thread_id,
            NewEntry {
                timestamp: now,
                turn_id: None,
                body: EntryBody::Patch {
                    item_id: item_id.clone(),
                    patch: Patch::MarkRewound {
                        rewind_id: rewind_id.clone(),
                    },
                },
            },
        )?;
    }

    if !to_mark.is_empty() {
        // Supersede any queued Rewind command from an earlier `thread_rewind` before pushing a new
        // native Rewind or falling back to a Handoff session.
        outbox::remove_rewinds(tx, thread_id)?;
        match plan_native_rewind(
            &thread,
            &current_session,
            next_session.is_some(),
            slice,
            target_pos,
            profiles,
        ) {
            Some(NativeRewind::Claude(anchor)) => {
                // Keep `last_anchor` at the disk tip so external catch-up stays quiet until
                // another program actually writes past it.
                harness_sessions::set_pending_rewind(tx, thread_id, Some(&anchor))?;
                if current_session.process.is_some() {
                    let command =
                        Command::new(fresh_command_id(now)?, CommandBody::RewindTo { anchor });
                    outbox::push(tx, thread_id, &command)?;
                }
            }
            Some(NativeRewind::Command(anchor)) => {
                let command =
                    Command::new(fresh_command_id(now)?, CommandBody::RewindTo { anchor });
                outbox::push(tx, thread_id, &command)?;
            }
            None => {
                harness_sessions::set_pending_rewind(tx, thread_id, None)?;
                leave_session(
                    tx,
                    thread_id,
                    SessionStart::Handoff {
                        reason: HandoffReason::Rewind,
                    },
                    now,
                )?;
            }
        }
    }

    index::publish(tx, thread_id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadRewound { rewind_id }))
}

enum NativeRewind {
    /// Persist `pending_rewind`, and tell the running Claude process (if any) via `RewindTo`.
    Claude(Anchor),
    /// Send `CommandBody::RewindTo { anchor }` through the outbox (pi or live ACP).
    Command(Anchor),
}

fn plan_native_rewind(
    thread: &Thread,
    session: &HarnessSession,
    is_leaving_session: bool,
    items: &[Item],
    target_pos: usize,
    profiles: &Profiles,
) -> Option<NativeRewind> {
    if is_leaving_session
        || !session.resumable
        || session.native_id.is_none()
        || items[target_pos].session_index != session.index
    {
        return None;
    }
    let profile = profiles.find(&thread.profile).ok()?;
    let key = profiles.continuation_key(&profile);
    if !can_resume(session, &key, profiles) {
        return None;
    }
    let (static_caps, _) = adapter::supported(profile.harness);
    if !static_caps.supports(Capability::Rewind) {
        return None;
    }
    match (profile.harness.id, profile.harness.protocol) {
        ("agy", _) => None,
        (_, Protocol::Claude) => {
            if session
                .capabilities
                .as_ref()
                .is_some_and(|live| !live.supports(Capability::Rewind))
            {
                return None;
            }
            let anchor = resolve_anchor(items, target_pos, session.index, AnchorKind::ClaudeUuid)?;
            Some(NativeRewind::Claude(anchor))
        }
        (_, Protocol::Pi) => {
            if session
                .capabilities
                .as_ref()
                .is_some_and(|live| !live.supports(Capability::Rewind))
            {
                return None;
            }
            let anchor = resolve_anchor(items, target_pos, session.index, AnchorKind::PiEntryId)?;
            Some(NativeRewind::Command(anchor))
        }
        (_, Protocol::Acp) => {
            let process = session.process.as_ref()?;
            if process.stale || !session.supports(Capability::Rewind) {
                return None;
            }
            let anchor =
                resolve_anchor(items, target_pos, session.index, AnchorKind::AcpMessageId)?;
            let adapter = HarnessAdapter::restore(&process.adapter_state).ok()?;
            adapter
                .can_rewind_to(&anchor)
                .then_some(NativeRewind::Command(anchor))
        }
        _ => None,
    }
}
