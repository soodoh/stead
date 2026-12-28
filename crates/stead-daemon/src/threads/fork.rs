//! Thread Fork: creates a new Thread at any kept, unscoped item in a parent Thread's log.
//!
//! The new Thread inherits its parent's Project, working directory, profile, model, effort, model
//! options, access level and plan mode. Its log starts with [`ItemKind::ForkOrigin`] followed by copies of the
//! parent's kept items up to and including the fork point (with fresh item ids on session 0,
//! preserving each copied item's Turn id on its create entry and closing any unclosed Turn so the
//! Fork starts idle).
//!
//! When the parent's Harness session at the fork point can be forked natively, copied items from
//! that session keep their anchors and session 0 records [`SessionStart::Fork`]; otherwise all
//! anchors are stripped and session 0 starts with a [`HandoffReason::Fork`] Handoff.

use stead_harness::catalogue::{Harness, Protocol};
use stead_harness::{Anchor, AnchorKind, Capability, NativeSessionId};
use stead_protocol::Timestamp;
use stead_protocol::request::{ErrorCode, Outcome, ResponseBody};
use stead_protocol::thread::{Thread, ThreadParent, ThreadState};
use stead_protocol::thread_log::{
    ApprovalAnswer, ApprovalDecision, EntryBody, HandoffReason, InterruptReason, Item, ItemId,
    ItemKind, ItemStatus, Origin, QuestionAnswer, Resolution, ThreadId, TurnId, TurnOutcome,
};

use super::{add_item, fresh_id, index, refuse, unknown_thread};
use crate::database::harness_sessions::{self, HarnessSession, SessionStart};
use crate::database::thread_log::{self, NewEntry};
use crate::database::{WriteTx, threads};
use crate::handoff;
use crate::harnesses::adapter::{self, HarnessAdapter};
use crate::profile::{ContinuationKey, Profiles};

/// Answers a `thread_fork` request that passed [`super::check`].
pub fn fork(
    tx: &mut WriteTx<'_>,
    parent_id: &ThreadId,
    item_id: &ItemId,
    title: Option<String>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let Some(parent) = threads::get(tx, parent_id)? else {
        return Ok(unknown_thread());
    };
    let Some((_, parent_items)) = thread_log::snapshot(tx, parent_id)? else {
        return Ok(unknown_thread());
    };
    let slice = parent_items.as_slice();
    let Some(fork_pos) = slice.iter().position(|item| item.id == *item_id) else {
        return Ok(refuse(
            ErrorCode::UnknownItem,
            "there is no such item in the Thread log",
        ));
    };
    let fork_item = &slice[fork_pos];
    if fork_item.rewound_by.is_some() {
        return Ok(refuse(
            ErrorCode::InvalidItem,
            "cannot fork at a rewound item",
        ));
    }
    if fork_item.scope.is_some() {
        return Ok(refuse(
            ErrorCode::InvalidItem,
            "cannot fork at a Subagent item",
        ));
    }
    if is_waiting_user_message(fork_item) {
        return Ok(refuse(
            ErrorCode::ThreadWorking,
            "cannot fork at a message that is still waiting for a Turn",
        ));
    }

    let parent_session = harness_sessions::get(tx, parent_id, fork_item.session_index)?;
    let native_plan = plan_native_fork(&parent, parent_session.as_ref(), slice, fork_pos, profiles);
    let inherited_model_options = harness_sessions::current_optional(tx, parent_id)?
        .and_then(|session| session.model_options)
        .or_else(|| parent_session.and_then(|session| session.model_options));

    let mut thread = Thread {
        id: ThreadId::new(fresh_id(now)?.to_string()),
        project_id: parent.project_id.clone(),
        cwd: parent.cwd.clone(),
        title,
        state: ThreadState::Idle,
        profile: parent.profile.clone(),
        model: parent.model.clone(),
        effort: parent.effort.clone(),
        model_options: parent.model_options.clone(),
        access_level: parent.access_level,
        plan_mode: parent.plan_mode,
        parent: Some(Box::new(ThreadParent::Fork {
            thread_id: parent.id.clone(),
            item_id: item_id.clone(),
        })),
    };
    threads::create(tx, &thread, now)?;
    threads::touch_activity(tx, &thread.id, now)?;
    threads::set_state(tx, &thread.id, ThreadState::Idle)?;
    thread.state = threads::state(tx, &thread.id)?.unwrap_or(thread.state);

    let (start, continuation_key) = match &native_plan {
        Some(plan) => (
            SessionStart::Fork {
                parent_session_id: plan.parent_session_id.clone(),
                at: plan.at.clone(),
            },
            Some(&plan.continuation_key),
        ),
        None => (
            SessionStart::Handoff {
                reason: HandoffReason::Fork,
            },
            None,
        ),
    };
    harness_sessions::create_first_fork(
        tx,
        &thread.id,
        start,
        continuation_key,
        inherited_model_options.as_ref(),
    )?;

    add_item(
        tx,
        &thread.id,
        0,
        ItemKind::ForkOrigin {
            parent_thread_id: parent.id.clone(),
            parent_item_id: item_id.clone(),
        },
        now,
    )?;

    let fork_session_index = fork_item.session_index;
    let keep_anchors = native_plan.is_some();
    let mut open_turn: Option<TurnId> = None;
    let mut last_copied_seq = 0_u64;

    for orig in &slice[..=fork_pos] {
        if orig.rewound_by.is_some()
            || is_waiting_user_message(orig)
            || matches!(
                orig.kind,
                ItemKind::ForkOrigin { .. } | ItemKind::Rewind { .. } | ItemKind::Handoff { .. }
            )
        {
            continue;
        }
        if orig.scope.is_none() {
            match &orig.kind {
                ItemKind::TurnStarted { .. } => open_turn = orig.turn_id.clone(),
                ItemKind::TurnFinished { .. } => open_turn = None,
                _ => {}
            }
        }
        let anchor =
            (keep_anchors && orig.scope.is_none() && orig.session_index == fork_session_index)
                .then(|| orig.anchor.clone())
                .flatten();
        let (kind, resolution) = settle_copied_item(orig);
        let copied = Item {
            id: ItemId::new(fresh_id(now)?.to_string()),
            // `fold` sets `Item.turn_id` from `Entry.turn_id` and ignores one inside `Create`.
            turn_id: None,
            scope: orig.scope.clone(),
            session_index: 0,
            anchor,
            origin: orig.origin,
            rewound_by: None,
            resolution,
            kind,
        };
        let entry = thread_log::append(
            tx,
            &thread.id,
            NewEntry {
                timestamp: now,
                turn_id: orig.turn_id.clone(),
                body: EntryBody::Create { item: copied },
            },
        )?;
        last_copied_seq = entry.seq;
    }

    if let Some(turn_id) = open_turn {
        let outcome = slice[fork_pos + 1..]
            .iter()
            .find_map(|item| {
                if item.rewound_by.is_some()
                    || item.scope.is_some()
                    || item.turn_id.as_ref() != Some(&turn_id)
                {
                    return None;
                }
                match item.kind {
                    ItemKind::TurnFinished { outcome } => Some(outcome),
                    _ => None,
                }
            })
            .unwrap_or(TurnOutcome::Interrupted {
                reason: InterruptReason::User,
            });
        let finished = Item {
            id: ItemId::new(fresh_id(now)?.to_string()),
            turn_id: None,
            scope: None,
            session_index: 0,
            anchor: None,
            origin: Origin::Live,
            rewound_by: None,
            resolution: None,
            kind: ItemKind::TurnFinished { outcome },
        };
        thread_log::append(
            tx,
            &thread.id,
            NewEntry {
                timestamp: now,
                turn_id: Some(turn_id),
                body: EntryBody::Create { item: finished },
            },
        )?;
    }

    if let Some(plan) = &native_plan {
        if plan.needs_anchor_translation && last_copied_seq > 0 {
            harness_sessions::set_fork_anchor_limit(tx, &thread.id, Some(last_copied_seq))?;
        }
    } else {
        handoff::record_fork_handoff(tx, &thread.id, now)?;
    }

    index::publish(tx, &thread.id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadForked {
        thread: Box::new(thread),
    }))
}

/// How to launch a native Fork, when the parent session and Harness support it.
struct NativeForkPlan {
    parent_session_id: NativeSessionId,
    at: Option<Anchor>,
    continuation_key: ContinuationKey,
    needs_anchor_translation: bool,
}

/// Whether a process launched with `key` can natively fork a Harness session under `harness`.
pub(crate) fn can_fork(
    session: &HarnessSession,
    key: &ContinuationKey,
    harness: &'static Harness,
    profiles: &Profiles,
) -> bool {
    let (static_caps, _) = adapter::supported(harness);
    static_caps.supports(Capability::Fork)
        && session
            .capabilities
            .as_ref()
            .is_none_or(|it| it.supports(Capability::Fork))
        && match &session.continuation_key {
            Some(own) => own == key,
            None => profiles.first_continuation_key() == *key,
        }
}

fn plan_native_fork(
    parent: &Thread,
    parent_session: Option<&HarnessSession>,
    items: &[Item],
    fork_pos: usize,
    profiles: &Profiles,
) -> Option<NativeForkPlan> {
    let parent_session = parent_session?;
    if !parent_session.resumable {
        return None;
    }
    let parent_session_id = parent_session.native_id.clone()?;
    let profile = profiles.find(&parent.profile).ok()?;
    let key = profiles.continuation_key(&profile);
    if !can_fork(parent_session, &key, profile.harness, profiles) {
        return None;
    }

    let session_index = items[fork_pos].session_index;
    let at_tip = parent_session.pending_rewind.is_none()
        && is_at_session_tip(items, fork_pos, session_index);
    let (at, needs_anchor_translation) = match (profile.harness.id, profile.harness.protocol) {
        ("agy", _) => {
            if !at_tip {
                return None;
            }
            (None, false)
        }
        (_, Protocol::Claude) => {
            let anchor = resolve_anchor(items, fork_pos, session_index, AnchorKind::ClaudeUuid)?;
            (Some(anchor), true)
        }
        (_, Protocol::Pi) => {
            let anchor = resolve_anchor(items, fork_pos, session_index, AnchorKind::PiEntryId)?;
            (Some(anchor), false)
        }
        (_, Protocol::Acp) => {
            if at_tip {
                // ACP v1 rejects `at: Some(_)`, and ACP v2 agents typically announce cursors
                // before user messages rather than after the tip message.
                (None, false)
            } else {
                let anchor =
                    resolve_anchor(items, fork_pos, session_index, AnchorKind::AcpMessageId)?;
                if let Some(process) = &parent_session.process
                    && let Ok(adapter) = HarnessAdapter::restore(&process.adapter_state)
                    && !adapter.can_fork_at(&anchor)
                {
                    return None;
                }
                (Some(anchor), false)
            }
        }
        _ => return None,
    };

    Some(NativeForkPlan {
        parent_session_id,
        at,
        continuation_key: key,
        needs_anchor_translation,
    })
}

/// Resolves the Harness-native anchor for `items[target_pos]` within `session_index`.
///
/// If the target item carries its own anchor, that anchor is used directly. If the target is a
/// non-conversation boundary or metadata item (such as `turn_finished` or `context_usage`), this
/// walks backward over kept unscoped items in the same session without crossing any unanchored
/// conversation item or `fresh_session` boundary.
pub(super) fn resolve_anchor(
    items: &[Item],
    target_pos: usize,
    session_index: u32,
    kind: AnchorKind,
) -> Option<Anchor> {
    let target = &items[target_pos];
    if let Some(anchor) = target.anchor.as_ref().filter(|a| !a.as_str().is_empty()) {
        return Some(Anchor::new(kind, anchor.as_str()));
    }
    if requires_own_anchor(&target.kind) {
        return None;
    }
    for item in items[..target_pos].iter().rev() {
        if item.rewound_by.is_some() || item.scope.is_some() {
            continue;
        }
        if item.session_index != session_index || matches!(item.kind, ItemKind::FreshSession) {
            break;
        }
        if let Some(anchor) = item.anchor.as_ref().filter(|a| !a.as_str().is_empty()) {
            return Some(Anchor::new(kind, anchor.as_str()));
        }
        if requires_own_anchor(&item.kind) {
            return None;
        }
    }
    None
}

/// Whether cutting at an earlier anchor would drop this item if it lacks its own anchor.
fn requires_own_anchor(kind: &ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::UserMessage {
            withdrawn: false,
            ..
        } | ItemKind::AssistantMessage { .. }
            | ItemKind::Reasoning { .. }
            | ItemKind::ToolCall { .. }
            | ItemKind::FreshSession
    )
}

/// Whether `items[pos]` is at the completed tip of `session_index`:
/// - No Turn in `session_index` at or before `pos` (including `items[pos]`'s own Turn, if any) is
///   still open without a closing `TurnFinished` in `session_index` (so a whole-session native
///   Fork never races an active Turn).
/// - No unscoped conversation item exists in `session_index` after `pos` (including items marked
///   rewound, because a Handoff Rewind leaves those Turns in the parent session on disk), except
///   a trailing `TurnFinished` that closes `items[pos]`'s own Turn.
pub(crate) fn is_at_session_tip(items: &[Item], pos: usize, session_index: u32) -> bool {
    if is_waiting_user_message(&items[pos]) {
        return false;
    }
    let has_turn_finished = |turn_id: &TurnId| {
        items.iter().any(|item| {
            item.scope.is_none()
                && item.session_index == session_index
                && item.turn_id.as_ref() == Some(turn_id)
                && matches!(item.kind, ItemKind::TurnFinished { .. })
        })
    };
    let target_turn = items[pos].turn_id.as_ref();
    if let Some(turn_id) = target_turn
        && !has_turn_finished(turn_id)
    {
        return false;
    }
    let has_open_turn = items[..=pos].iter().any(|item| {
        item.scope.is_none()
            && item.session_index == session_index
            && matches!(item.kind, ItemKind::TurnStarted { .. })
            && item
                .turn_id
                .as_ref()
                .is_none_or(|turn_id| !has_turn_finished(turn_id))
    });
    if has_open_turn {
        return false;
    }
    !items[pos + 1..].iter().any(|item| {
        if item.scope.is_some() || item.session_index != session_index {
            return false;
        }
        match &item.kind {
            ItemKind::TurnFinished { .. } => {
                // Allow only the closing `TurnFinished` of `items[pos]`'s own Turn.
                target_turn.is_none() || item.turn_id.as_ref() != target_turn
            }
            ItemKind::UserMessage {
                withdrawn: false, ..
            }
            | ItemKind::AssistantMessage { .. }
            | ItemKind::Reasoning { .. }
            | ItemKind::ToolCall { .. }
            | ItemKind::TurnStarted { .. }
            | ItemKind::Plan { .. }
            | ItemKind::TodoList { .. }
            | ItemKind::SubagentStarted { .. } => true,
            _ => false,
        }
    })
}

/// Whether `item` is a live unscoped user message still waiting for a Turn to take it.
fn is_waiting_user_message(item: &Item) -> bool {
    item.origin == Origin::Live
        && item.scope.is_none()
        && item.turn_id.is_none()
        && matches!(
            item.kind,
            ItemKind::UserMessage {
                withdrawn: false,
                ..
            }
        )
}

/// Returns a settled copy of `orig`'s kind and resolution so a Fork never inherits in-progress
/// tool calls/subagents or unresolved approval requests/questions.
fn settle_copied_item(orig: &Item) -> (ItemKind, Option<Resolution>) {
    let mut kind = orig.kind.clone();
    let mut resolution = orig.resolution.clone();
    match &mut kind {
        ItemKind::ToolCall { status, .. } | ItemKind::SubagentStarted { status, .. } => {
            if matches!(status, ItemStatus::Pending | ItemStatus::InProgress) {
                *status = ItemStatus::Stopped;
            }
        }
        ItemKind::ApprovalRequest { .. } if resolution.is_none() => {
            let answer = ApprovalAnswer {
                decision: ApprovalDecision::Cancelled,
                option_id: None,
                message: None,
            };
            resolution = Some(Resolution {
                answer: serde_json::to_value(answer).expect("cancelled approval serializes"),
                device_id: None,
                thread_id: None,
            });
        }
        ItemKind::Question { .. } if resolution.is_none() => {
            let answer = QuestionAnswer::Cancelled;
            resolution = Some(Resolution {
                answer: serde_json::to_value(answer).expect("cancelled question serializes"),
                device_id: None,
                thread_id: None,
            });
        }
        _ => {}
    }
    (kind, resolution)
}

#[cfg(test)]
mod tests {
    use stead_protocol::thread_log::{NoticeLevel, RewindId, TurnCause};

    use super::*;

    fn item(id: &str, session_index: u32, turn_id: Option<&str>, kind: ItemKind) -> Item {
        Item {
            id: ItemId::new(id),
            session_index,
            turn_id: turn_id.map(TurnId::new),
            scope: None,
            origin: Origin::Live,
            anchor: None,
            rewound_by: None,
            resolution: None,
            kind,
        }
    }

    fn completed_turn(prefix: &str, session_index: u32, turn_id: &str) -> Vec<Item> {
        vec![
            item(
                &format!("{prefix}-u"),
                session_index,
                Some(turn_id),
                ItemKind::UserMessage {
                    text: "hi".to_owned(),
                    attachments: Vec::new(),
                    withdrawn: false,
                    sender: None,
                },
            ),
            item(
                &format!("{prefix}-ts"),
                session_index,
                Some(turn_id),
                ItemKind::TurnStarted {
                    cause: TurnCause::Message,
                },
            ),
            item(
                &format!("{prefix}-a"),
                session_index,
                Some(turn_id),
                ItemKind::AssistantMessage {
                    text: "hello".to_owned(),
                },
            ),
            item(
                &format!("{prefix}-tf"),
                session_index,
                Some(turn_id),
                ItemKind::TurnFinished {
                    outcome: TurnOutcome::Completed,
                },
            ),
        ]
    }

    #[test]
    fn is_at_session_tip_handles_completed_and_open_turns() {
        let completed = completed_turn("t1", 0, "turn-1");
        assert!(
            is_at_session_tip(&completed, 2, 0),
            "last AssistantMessage of a completed Turn is at session tip"
        );
        assert!(
            is_at_session_tip(&completed, 3, 0),
            "TurnFinished of a completed Turn is at session tip"
        );
        assert!(
            !is_at_session_tip(&completed, 0, 0),
            "UserMessage followed by AssistantMessage is not at session tip"
        );

        // Mid-Turn (no TurnFinished yet): neither AssistantMessage nor trailing Notice is at tip.
        let mut open = completed[..3].to_vec();
        assert!(
            !is_at_session_tip(&open, 2, 0),
            "streaming AssistantMessage in an open Turn must not count as session tip"
        );
        open.push(item(
            "t1-notice",
            0,
            None,
            ItemKind::Notice {
                level: NoticeLevel::Info,
                text: "working".to_owned(),
            },
        ));
        assert!(
            !is_at_session_tip(&open, 3, 0),
            "unscoped Notice during an open Turn must not count as session tip"
        );

        // Completed Turn 1 followed by a rewound Turn 2 on the same session is NOT at tip.
        let mut with_rewound_turn2 = completed.clone();
        let mut turn2 = completed_turn("t2", 0, "turn-2");
        for entry in &mut turn2 {
            entry.rewound_by = Some(RewindId::new("rw-1"));
        }
        with_rewound_turn2.extend(turn2);
        assert!(
            !is_at_session_tip(&with_rewound_turn2, 2, 0),
            "rewound Turn 2 on session 0 means session 0 is past Turn 1 on disk"
        );

        // Completed Turn 1 on session 0 followed by Turn 2 on session 1 leaves session 0 at tip.
        let mut across_sessions = completed;
        across_sessions.extend(completed_turn("t2", 1, "turn-2"));
        assert!(is_at_session_tip(&across_sessions, 2, 0));
    }
}
