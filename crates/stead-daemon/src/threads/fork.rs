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
use crate::database::harness_sessions::{self, HarnessSession, PromptInstructions, SessionStart};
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
    if let Some(worktree) =
        crate::worktrees::containing_canonical(tx, std::path::Path::new(&parent.cwd))?
        && worktree.stage == crate::database::worktrees::Stage::Removing
    {
        return Ok(Outcome::Error(crate::worktrees::worktree_failed(
            crate::worktrees::removing_message(&worktree.path),
        )));
    }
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
    let parent_instructions_fp = parent_session
        .as_ref()
        .and_then(|session| session.instructions_fingerprint.clone());
    let parent_compacted_at_seq = parent_session
        .as_ref()
        .and_then(|session| session.instructions_compacted_at_seq);
    let parent_prompt_instructions = parent_session
        .as_ref()
        .and_then(|session| session.prompt_instructions.clone());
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
    let cut_before_compaction = match (&native_plan, parent_compacted_at_seq) {
        (Some(plan), Some(compacted_seq)) if plan.at.is_some() => {
            let cut_seq = match &plan.at_item_id {
                Some(at_id) => thread_log::created_seq(tx, parent_id, at_id)?,
                None => None,
            };
            cut_seq.is_none_or(|seq| seq <= compacted_seq)
        }
        _ => false,
    };
    let inherit_instructions_fp =
        native_plan.is_some() && parent_instructions_fp.is_some() && !cut_before_compaction;
    if inherit_instructions_fp && let Some(fingerprint) = parent_instructions_fp.as_deref() {
        harness_sessions::set_instructions_fingerprint(tx, &thread.id, Some(fingerprint))?;
    }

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
    let pre_compaction_item_ids = match (inherit_instructions_fp, parent_compacted_at_seq) {
        (true, Some(parent_cseq)) => Some(thread_log::created_item_ids_up_to(
            tx,
            parent_id,
            parent_cseq,
        )?),
        _ => None,
    };
    let mut copied_compacted_at_seq: Option<u64> = None;
    let mut copied_prompt_instructions: Option<PromptInstructions> = None;
    let mut kept_turn_work: std::collections::BTreeSet<TurnId> = std::collections::BTreeSet::new();
    let mut copied_turn_diffs: std::collections::BTreeSet<TurnId> =
        std::collections::BTreeSet::new();

    for orig in &slice[..=fork_pos] {
        // A Rewind to a Turn's `AssistantMessage` marks its trailing `TurnDiff` rewound even
        // though the Turn's work is kept; preserve that `TurnDiff` in Forks so refs stay live.
        let keep_rewound_turn_diff = orig.rewound_by.is_some()
            && orig.scope.is_none()
            && matches!(orig.kind, ItemKind::TurnDiff { .. })
            && orig.turn_id.as_ref().is_some_and(|tid| {
                kept_turn_work.contains(tid) && !copied_turn_diffs.contains(tid)
            });

        if (orig.rewound_by.is_some() && !keep_rewound_turn_diff)
            || is_waiting_user_message(orig)
            || matches!(
                orig.kind,
                ItemKind::ForkOrigin { .. } | ItemKind::Rewind { .. } | ItemKind::Handoff { .. }
            )
        {
            continue;
        }
        if orig.scope.is_none() {
            if let Some(tid) = &orig.turn_id {
                if !crate::checkpoints::is_pre_work_turn_item(&orig.kind)
                    && !matches!(orig.kind, ItemKind::TurnDiff { .. })
                {
                    kept_turn_work.insert(tid.clone());
                }
                if matches!(orig.kind, ItemKind::TurnDiff { .. }) {
                    copied_turn_diffs.insert(tid.clone());
                }
            }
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
        let copied_id = ItemId::new(fresh_id(now)?.to_string());
        if keep_anchors
            && orig.session_index == fork_session_index
            && let Some(delivered) = &parent_prompt_instructions
            && delivered.item_id.as_ref() == Some(&orig.id)
        {
            copied_prompt_instructions = Some(PromptInstructions {
                fingerprint: delivered.fingerprint.clone(),
                item_id: Some(copied_id.clone()),
                anchor: delivered.anchor.clone(),
            });
        }
        let copied = Item {
            id: copied_id,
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
        if orig.session_index == fork_session_index
            && let Some(pre_compaction) = &pre_compaction_item_ids
            && pre_compaction.contains(&orig.id)
        {
            copied_compacted_at_seq = Some(entry.seq);
        }
        last_copied_seq = entry.seq;
    }

    if let Some(turn_id) = open_turn {
        let trailing_kept_items: Vec<&Item> = slice[fork_pos + 1..]
            .iter()
            .filter(|item| {
                item.rewound_by.is_none()
                    && item.scope.is_none()
                    && item.turn_id.as_ref() == Some(&turn_id)
            })
            .collect();
        let has_later_work = trailing_kept_items.iter().any(|item| {
            matches!(
                item.kind,
                ItemKind::UserMessage {
                    withdrawn: false,
                    ..
                } | ItemKind::AssistantMessage { .. }
                    | ItemKind::Reasoning { .. }
                    | ItemKind::ToolCall { .. }
                    | ItemKind::Plan { .. }
                    | ItemKind::SubagentStarted { .. }
            )
        });
        if !has_later_work
            && kept_turn_work.contains(&turn_id)
            && !copied_turn_diffs.contains(&turn_id)
            && let Some(turn_diff) = slice[fork_pos + 1..].iter().find(|item| {
                item.scope.is_none()
                    && item.turn_id.as_ref() == Some(&turn_id)
                    && matches!(item.kind, ItemKind::TurnDiff { .. })
            })
        {
            let copied_diff = Item {
                id: ItemId::new(fresh_id(now)?.to_string()),
                turn_id: None,
                scope: None,
                session_index: 0,
                anchor: None,
                origin: turn_diff.origin,
                rewound_by: None,
                resolution: None,
                kind: turn_diff.kind.clone(),
            };
            thread_log::append(
                tx,
                &thread.id,
                NewEntry {
                    timestamp: now,
                    turn_id: Some(turn_id.clone()),
                    body: EntryBody::Create { item: copied_diff },
                },
            )?;
        }
        let outcome = trailing_kept_items
            .iter()
            .find_map(|item| match item.kind {
                ItemKind::TurnFinished { outcome } => Some(outcome),
                _ => None,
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
        if inherit_instructions_fp && parent_compacted_at_seq.is_some() {
            harness_sessions::set_instructions_compacted_at_seq(
                tx,
                &thread.id,
                Some(copied_compacted_at_seq.unwrap_or(0)),
            )?;
        }
        if let Some(delivered) = copied_prompt_instructions.as_ref() {
            harness_sessions::set_prompt_instructions(tx, &thread.id, Some(delivered))?;
        }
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
    at_item_id: Option<ItemId>,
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
    let (at, at_item_id, needs_anchor_translation) =
        match (profile.harness.id, profile.harness.protocol) {
            ("agy", _) => {
                if !at_tip || has_rewound_conversation_in_session(items, fork_pos, session_index) {
                    return None;
                }
                (None, None, false)
            }
            (_, Protocol::Claude) => {
                let (item, anchor) =
                    resolve_anchor_item(items, fork_pos, session_index, AnchorKind::ClaudeUuid)?;
                (Some(anchor), Some(item.id.clone()), true)
            }
            (_, Protocol::Pi) => {
                let (item, anchor) =
                    resolve_anchor_item(items, fork_pos, session_index, AnchorKind::PiEntryId)?;
                (Some(anchor), Some(item.id.clone()), false)
            }
            (_, Protocol::Acp) => {
                if at_tip {
                    // ACP v1 rejects `at: Some(_)`, and ACP v2 agents typically announce cursors
                    // before user messages rather than after the tip message.
                    (None, None, false)
                } else {
                    let (item, anchor) = resolve_anchor_item(
                        items,
                        fork_pos,
                        session_index,
                        AnchorKind::AcpMessageId,
                    )?;
                    if let Some(process) = &parent_session.process
                        && let Ok(adapter) = HarnessAdapter::restore(&process.adapter_state)
                        && !adapter.can_fork_at(&anchor)
                    {
                        return None;
                    }
                    (Some(anchor), Some(item.id.clone()), false)
                }
            }
            _ => return None,
        };

    Some(NativeForkPlan {
        parent_session_id,
        at,
        at_item_id,
        continuation_key: key,
        needs_anchor_translation,
    })
}

/// Resolves the Harness-native anchor for `items[target_pos]` within `session_index`.
pub(super) fn resolve_anchor(
    items: &[Item],
    target_pos: usize,
    session_index: u32,
    kind: AnchorKind,
) -> Option<Anchor> {
    resolve_anchor_item(items, target_pos, session_index, kind).map(|(_, anchor)| anchor)
}

/// Resolves the Harness-native anchor and the item carrying it for `items[target_pos]` within
/// `session_index`.
///
/// If the target item carries its own anchor, that item and anchor are used directly. If the
/// target is a non-conversation boundary or metadata item (such as `turn_finished` or
/// `context_usage`), this walks backward over kept unscoped items in the same session without
/// crossing any unanchored conversation item or `fresh_session` boundary.
pub(super) fn resolve_anchor_item(
    items: &[Item],
    target_pos: usize,
    session_index: u32,
    kind: AnchorKind,
) -> Option<(&Item, Anchor)> {
    let target = &items[target_pos];
    if let Some(anchor) = target.anchor.as_ref().filter(|a| !a.as_str().is_empty()) {
        return Some((target, Anchor::new(kind, anchor.as_str())));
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
            return Some((item, Anchor::new(kind, anchor.as_str())));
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

/// Whether `kind` represents conversation or Turn content recorded in the Harness session.
pub(super) fn is_conversation_item(kind: &ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::TurnStarted { .. }
            | ItemKind::TurnFinished { .. }
            | ItemKind::UserMessage {
                withdrawn: false,
                ..
            }
            | ItemKind::AssistantMessage { .. }
            | ItemKind::Reasoning { .. }
            | ItemKind::ToolCall { .. }
            | ItemKind::Plan { .. }
            | ItemKind::TodoList { .. }
            | ItemKind::SubagentStarted { .. }
    )
}

/// Whether `items[..=pos]` contains any rewound unscoped conversation/Turn item in `session_index`.
fn has_rewound_conversation_in_session(items: &[Item], pos: usize, session_index: u32) -> bool {
    items[..=pos].iter().any(|item| {
        item.scope.is_none()
            && item.session_index == session_index
            && item.rewound_by.is_some()
            && is_conversation_item(&item.kind)
    })
}

/// Whether `items[pos]` is at the completed tip of `session_index`:
/// - `items[pos]` is kept and no live unscoped user message is waiting for a Turn in
///   `session_index` at or before `pos`.
/// - No Turn in `session_index` at or before `pos` (including `items[pos]`'s own Turn, if any) is
///   still open without a closing `TurnFinished` in `session_index` (so a whole-session native
///   Fork never races an active Turn).
/// - Walking backward from `pos` through unscoped items in `session_index` reaches a kept
///   conversation/Turn item before hitting any rewound conversation/Turn item or kept
///   `FreshSession` boundary (so forking at a `Rewind` marker, post-rewind `Notice`, or pre-Turn
///   item never launches a whole-session native Fork containing rewound Turns).
/// - No unscoped conversation/Turn item exists in `session_index` after `pos` (including items
///   marked rewound, because a Handoff Rewind leaves those Turns in the parent session on disk),
///   except a kept trailing `TurnFinished` that closes `items[pos]`'s own Turn.
pub(crate) fn is_at_session_tip(items: &[Item], pos: usize, session_index: u32) -> bool {
    if items[pos].rewound_by.is_some() {
        return false;
    }
    let has_waiting_message = items[..=pos].iter().any(|item| {
        item.rewound_by.is_none()
            && item.session_index == session_index
            && is_waiting_user_message(item)
    });
    if has_waiting_message {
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
    let mut has_kept_conversation = false;
    for item in items[..=pos].iter().rev() {
        if item.scope.is_some() || item.session_index != session_index {
            continue;
        }
        if item.rewound_by.is_none() && matches!(item.kind, ItemKind::FreshSession) {
            return false;
        }
        if is_conversation_item(&item.kind) {
            if item.rewound_by.is_some() {
                return false;
            }
            has_kept_conversation = true;
            break;
        }
    }
    if !has_kept_conversation {
        return false;
    }
    !items[pos + 1..].iter().any(|item| {
        if item.scope.is_some() || item.session_index != session_index {
            return false;
        }
        match &item.kind {
            ItemKind::TurnFinished { .. } => {
                // Allow only the kept closing `TurnFinished` of `items[pos]`'s own Turn.
                item.rewound_by.is_some()
                    || target_turn.is_none()
                    || item.turn_id.as_ref() != target_turn
            }
            kind => is_conversation_item(kind),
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

    #[test]
    fn is_at_session_tip_rejects_rewound_and_pre_turn_markers() {
        use stead_protocol::thread_log::{ProfileSlug, ProfileSwitch};

        let rw = RewindId::new("rw-1");

        // 1. Same-session rewind followed by `Rewind` marker and kept post-rewind non-conversation
        //    items (`Notice`, `ContextUsage`, `ProfileChanged`): none are at session tip.
        let mut same_session = completed_turn("t1", 0, "turn-1");
        let mut turn2 = completed_turn("t2", 0, "turn-2");
        for entry in &mut turn2 {
            entry.rewound_by = Some(rw.clone());
        }
        same_session.extend(turn2);
        let rewind_pos = same_session.len();
        same_session.push(item(
            "rw-marker",
            0,
            None,
            ItemKind::Rewind {
                rewind_id: rw.clone(),
                target_item_id: ItemId::new("t1-tf"),
            },
        ));
        let notice_pos = same_session.len();
        same_session.push(item(
            "rw-notice",
            0,
            None,
            ItemKind::Notice {
                level: NoticeLevel::Error,
                text: "rewind refused".to_owned(),
            },
        ));
        let usage_pos = same_session.len();
        same_session.push(item(
            "rw-usage",
            0,
            None,
            ItemKind::ContextUsage {
                used_tokens: 100,
                window_tokens: Some(1_000),
            },
        ));
        let profile_pos = same_session.len();
        same_session.push(item(
            "rw-profile",
            0,
            None,
            ItemKind::ProfileChanged {
                from_profile: ProfileSlug::new("a"),
                to_profile: ProfileSlug::new("b"),
                switch: ProfileSwitch::Native,
            },
        ));
        for (label, pos) in [
            ("Rewind", rewind_pos),
            ("Notice", notice_pos),
            ("ContextUsage", usage_pos),
            ("ProfileChanged", profile_pos),
        ] {
            assert!(
                !is_at_session_tip(&same_session, pos, 0),
                "same-session rewind + trailing {label} must not count as session tip"
            );
        }

        // After a subsequent completed kept Turn 3 on an in-place-rewound ACP v2 session,
        // Turn 3's tip IS at the session tip again.
        let turn3_start = same_session.len();
        same_session.extend(completed_turn("t3", 0, "turn-3"));
        assert!(
            is_at_session_tip(&same_session, turn3_start + 2, 0),
            "subsequent completed Turn after in-place rewind is at session tip"
        );
        assert!(
            is_at_session_tip(&same_session, turn3_start + 3, 0),
            "TurnFinished of subsequent completed Turn after in-place rewind is at session tip"
        );

        // 2. Cross-session rewind from Session 1 back to Session 0: `Rewind` marker and trailing
        //    `Notice` written on Session 1 must not count as Session 1's tip (neither when Session
        //    1 had rewound Turns nor when Session 1 was empty).
        let mut cross_session = completed_turn("t1", 0, "turn-1");
        let mut s1_turn = completed_turn("t2", 1, "turn-2");
        for entry in &mut s1_turn {
            entry.rewound_by = Some(rw.clone());
        }
        cross_session.extend(s1_turn);
        let cross_rw_pos = cross_session.len();
        cross_session.push(item(
            "cross-rw",
            1,
            None,
            ItemKind::Rewind {
                rewind_id: rw.clone(),
                target_item_id: ItemId::new("t1-tf"),
            },
        ));
        let cross_notice_pos = cross_session.len();
        cross_session.push(item(
            "cross-notice",
            1,
            None,
            ItemKind::Notice {
                level: NoticeLevel::Info,
                text: "switched".to_owned(),
            },
        ));
        assert!(!is_at_session_tip(&cross_session, cross_rw_pos, 1));
        assert!(!is_at_session_tip(&cross_session, cross_notice_pos, 1));
        // Session 0 itself was never rewound and remains at tip at `t1-tf`.
        assert!(is_at_session_tip(&cross_session, 3, 0));

        let mut cross_empty_s1 = completed_turn("t1", 0, "turn-1");
        let empty_s1_rw_pos = cross_empty_s1.len();
        cross_empty_s1.push(item(
            "empty-s1-rw",
            1,
            None,
            ItemKind::Rewind {
                rewind_id: rw.clone(),
                target_item_id: ItemId::new("t1-tf"),
            },
        ));
        assert!(!is_at_session_tip(&cross_empty_s1, empty_s1_rw_pos, 1));

        // 3. Full-session rewind on Session 0 back to a pre-Turn `Notice` or `ForkOrigin`:
        //    neither the pre-Turn marker nor the `Rewind` marker is at session tip.
        for pre_turn in [
            item(
                "pre-notice",
                0,
                None,
                ItemKind::Notice {
                    level: NoticeLevel::Info,
                    text: "settings warning".to_owned(),
                },
            ),
            item(
                "pre-origin",
                0,
                None,
                ItemKind::ForkOrigin {
                    parent_thread_id: ThreadId::new("parent"),
                    parent_item_id: ItemId::new("p-1"),
                },
            ),
        ] {
            let mut full_rewind = vec![pre_turn];
            assert!(
                !is_at_session_tip(&full_rewind, 0, 0),
                "pre-Turn marker alone has no kept conversation item"
            );
            let mut turn1 = completed_turn("t1", 0, "turn-1");
            for entry in &mut turn1 {
                entry.rewound_by = Some(rw.clone());
            }
            full_rewind.extend(turn1);
            let full_rw_pos = full_rewind.len();
            full_rewind.push(item(
                "full-rw",
                0,
                None,
                ItemKind::Rewind {
                    rewind_id: rw.clone(),
                    target_item_id: full_rewind[0].id.clone(),
                },
            ));
            assert!(!is_at_session_tip(&full_rewind, full_rw_pos, 0));
        }

        // 4. Rewound `TurnFinished` alone (rewinding to `a1` inside Turn 1) rejects both `a1` and
        //    the `Rewind` marker.
        let mut rewound_tf = completed_turn("t1", 0, "turn-1");
        rewound_tf[3].rewound_by = Some(rw.clone());
        rewound_tf.push(item(
            "rw-tf",
            0,
            None,
            ItemKind::Rewind {
                rewind_id: rw.clone(),
                target_item_id: ItemId::new("t1-a"),
            },
        ));
        assert!(!is_at_session_tip(&rewound_tf, 2, 0));
        assert!(!is_at_session_tip(&rewound_tf, 4, 0));

        // 5. Waiting user message followed by a trailing `Notice` is not at session tip.
        let mut waiting = completed_turn("t1", 0, "turn-1");
        waiting.push(item(
            "u-wait",
            0,
            None,
            ItemKind::UserMessage {
                text: "pending".to_owned(),
                attachments: Vec::new(),
                withdrawn: false,
                sender: None,
            },
        ));
        waiting.push(item(
            "after-wait",
            0,
            None,
            ItemKind::Notice {
                level: NoticeLevel::Info,
                text: "note".to_owned(),
            },
        ));
        assert!(!is_at_session_tip(&waiting, waiting.len() - 1, 0));

        // 6. Un-rewound completed Turn followed by a trailing `Notice` or no-op `Rewind` stays at
        //    session tip.
        let mut unrewound = completed_turn("t1", 0, "turn-1");
        unrewound.push(item(
            "tip-notice",
            0,
            None,
            ItemKind::Notice {
                level: NoticeLevel::Info,
                text: "done".to_owned(),
            },
        ));
        assert!(is_at_session_tip(&unrewound, unrewound.len() - 1, 0));
        unrewound.push(item(
            "noop-rw",
            0,
            None,
            ItemKind::Rewind {
                rewind_id: rw,
                target_item_id: ItemId::new("tip-notice"),
            },
        ));
        assert!(is_at_session_tip(&unrewound, unrewound.len() - 1, 0));
    }

    #[test]
    fn plan_native_fork_rejects_whole_session_fork_at_rewound_markers() {
        use std::collections::BTreeMap;
        use std::fs;
        use std::sync::Arc;

        use stead_harness::Capabilities;
        use stead_protocol::thread::{AccessLevel, BackgroundWorkReport};
        use stead_protocol::thread_log::HarnessAnchor;

        use crate::profile::ProfileSource;
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;

        let dir = std::env::temp_dir().join(format!(
            "stead-fork-plan-{}",
            crate::random::uuid().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("steady.toml");
        fs::write(
            &config_path,
            "[profiles.agy]\nharness = \"agy\"\n\n[profiles.codex]\nharness = \"codex\"\n",
        )
        .unwrap();
        let files = Arc::new(SettingsFiles::new(
            config_path,
            dir.join("secrets.json"),
            registry(),
        ));
        let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let source = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new(|name| (name == "HOME").then(|| "/home/dev".into())),
        };
        let profiles = source.current();

        let make_thread = |profile: &str| Thread {
            id: ThreadId::new("parent"),
            project_id: None,
            cwd: "/".to_owned(),
            title: None,
            state: ThreadState::Idle,
            profile: profile.to_owned(),
            model: None,
            effort: None,
            model_options: BTreeMap::new(),
            access_level: AccessLevel::FullAccess,
            plan_mode: false,
            parent: None,
        };
        let make_session = |profile_slug: &str, index: u32, native_id: &str| {
            let profile = profiles.find(profile_slug).unwrap();
            let mut caps = Capabilities::empty();
            caps.insert(Capability::Fork);
            caps.insert(Capability::Resume);
            HarnessSession {
                index,
                start: None,
                native_id: Some(NativeSessionId::new(native_id)),
                resumable: true,
                continuation_key: Some(profiles.continuation_key(&profile)),
                capabilities: Some(caps),
                commands: Vec::new(),
                suggested_reply: None,
                model_options: None,
                background_work: BackgroundWorkReport::default(),
                last_anchor: None,
                pending_rewind: None,
                fork_anchor_limit: None,
                stead_mcp: crate::database::harness_sessions::SteadMcpState::Unknown,
                instructions_fingerprint: None,
                instructions_compacted_at_seq: None,
                prompt_instructions: None,
                process: None,
            }
        };

        let agy_thread = make_thread("agy");
        let acp_thread = make_thread("codex");
        let agy_s0 = make_session("agy", 0, "agy-s0");
        let acp_s0 = make_session("codex", 0, "acp-s0");
        let agy_s1 = make_session("agy", 1, "agy-s1");
        let acp_s1 = make_session("codex", 1, "acp-s1");
        let rw = RewindId::new("rw-1");

        // 1. Same-session rewind + fork at `Rewind` / trailing `Notice`:
        //    - `agy` falls back to Handoff (`None`) instead of whole-session fork.
        //    - ACP falls back to anchored `at: Some(a1)` (not whole-session `at: None`).
        let mut same_session = completed_turn("t1", 0, "turn-1");
        same_session[2].anchor = Some(HarnessAnchor::new("msg-1"));
        let mut turn2 = completed_turn("t2", 0, "turn-2");
        for entry in &mut turn2 {
            entry.rewound_by = Some(rw.clone());
        }
        same_session.extend(turn2);
        let rw_pos = same_session.len();
        same_session.push(item(
            "rw-1",
            0,
            None,
            ItemKind::Rewind {
                rewind_id: rw.clone(),
                target_item_id: ItemId::new("t1-tf"),
            },
        ));
        let notice_pos = same_session.len();
        same_session.push(item(
            "n-1",
            0,
            None,
            ItemKind::Notice {
                level: NoticeLevel::Error,
                text: "rewind refused".to_owned(),
            },
        ));
        for pos in [rw_pos, notice_pos] {
            assert!(
                plan_native_fork(&agy_thread, Some(&agy_s0), &same_session, pos, &profiles)
                    .is_none(),
                "agy must not plan native fork at rewound marker pos {pos}"
            );
            let acp_plan =
                plan_native_fork(&acp_thread, Some(&acp_s0), &same_session, pos, &profiles)
                    .expect("ACP resolves kept anchor when anchored");
            assert_eq!(acp_plan.at, Some(Anchor::acp_message_id("msg-1")));
        }

        // Subsequent completed Turn 3 on Session 0: ACP v2 allows whole-session tip fork again,
        // while `agy` (which never rewinds in place) still falls back to Handoff.
        let t3_start = same_session.len();
        same_session.extend(completed_turn("t3", 0, "turn-3"));
        assert!(
            plan_native_fork(
                &agy_thread,
                Some(&agy_s0),
                &same_session,
                t3_start + 2,
                &profiles
            )
            .is_none()
        );
        let acp_t3 = plan_native_fork(
            &acp_thread,
            Some(&acp_s0),
            &same_session,
            t3_start + 2,
            &profiles,
        )
        .expect("ACP v2 allows whole-session tip fork after post-rewind Turn");
        assert_eq!(acp_t3.at, None);

        // 2. Cross-session rewind from Session 1 back to Session 0 + fork at `Rewind` on Session 1:
        //    both `agy` and ACP fall back to Handoff (`None`).
        let mut cross = completed_turn("t1", 0, "turn-1");
        cross[2].anchor = Some(HarnessAnchor::new("msg-1"));
        let mut s1_turn = completed_turn("t2", 1, "turn-2");
        s1_turn[2].anchor = Some(HarnessAnchor::new("msg-2"));
        for entry in &mut s1_turn {
            entry.rewound_by = Some(rw.clone());
        }
        cross.extend(s1_turn);
        let cross_rw = cross.len();
        cross.push(item(
            "rw-cross",
            1,
            None,
            ItemKind::Rewind {
                rewind_id: rw.clone(),
                target_item_id: ItemId::new("t1-tf"),
            },
        ));
        assert!(
            plan_native_fork(&agy_thread, Some(&agy_s1), &cross, cross_rw, &profiles).is_none()
        );
        assert!(
            plan_native_fork(&acp_thread, Some(&acp_s1), &cross, cross_rw, &profiles).is_none()
        );

        // 3. Full-session rewind on Session 0 back to pre-Turn `Notice` + fork at `Rewind`:
        //    both `agy` and ACP fall back to Handoff (`None`).
        let mut full = vec![item(
            "pre",
            0,
            None,
            ItemKind::Notice {
                level: NoticeLevel::Info,
                text: "warning".to_owned(),
            },
        )];
        let mut s0_turn = completed_turn("t1", 0, "turn-1");
        s0_turn[2].anchor = Some(HarnessAnchor::new("msg-1"));
        for entry in &mut s0_turn {
            entry.rewound_by = Some(rw.clone());
        }
        full.extend(s0_turn);
        let full_rw = full.len();
        full.push(item(
            "rw-full",
            0,
            None,
            ItemKind::Rewind {
                rewind_id: rw,
                target_item_id: ItemId::new("pre"),
            },
        ));
        assert!(plan_native_fork(&agy_thread, Some(&agy_s0), &full, full_rw, &profiles).is_none());
        assert!(plan_native_fork(&acp_thread, Some(&acp_s0), &full, full_rw, &profiles).is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
