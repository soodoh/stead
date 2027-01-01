//! Thread Rewind: takes a Thread's conversation (and optionally its working-tree files) back to
//! an earlier item, or to before a message, without deleting history from its log.
//!
//! Writes an [`ItemKind::Rewind`] marker and one [`Patch::MarkRewound`] for every kept item that
//! the [`RewindPoint`] leaves behind (never overwriting earlier `rewound_by` ids and never marking
//! the marker itself). Then rewinds the Harness natively via `rewind_to(anchor)` (or Claude's `pending_rewind`) when
//! supported, or falls back to a [`HandoffReason::Rewind`] Handoff of the kept log otherwise.
//!
//! When `mode` is [`RewindMode::FilesToo`], [`rewind_with_files`] enforces ADR 0008 safety before
//! touching disk: refuses when another live Thread shares the workspace, writes a `pre-rewind`
//! safety ref before modifying files, and restores from `pre-rewind` on any git or commit failure.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use stead_harness::catalogue::Protocol;
use stead_harness::{Anchor, AnchorKind, Capability, Command, CommandBody};
use stead_protocol::Timestamp;
use stead_protocol::request::{ErrorCode, Outcome, ResponseBody, RewindMode};
use stead_protocol::server::DedupeKey;
use stead_protocol::thread::{Thread, ThreadState};
use stead_protocol::thread_log::{
    EntryBody, HandoffReason, Item, ItemId, ItemKind, Patch, RewindId, SubagentId, ThreadId, TurnId,
};

use super::fork::{is_conversation_item, resolve_anchor, resolve_anchor_item};
use super::stead_messages::forget_interrupted_turn;
use super::{add_item, fresh_command_id, fresh_id, index, leave_session, refuse, unknown_thread};
use crate::attachments::AttachmentFiles;
use crate::checkpoints::{self, git as checkpoint_git};
use crate::connections::Clock;
use crate::database::harness_sessions::{self, HarnessSession, SessionStart};
use crate::database::thread_log::{self, NewEntry};
use crate::database::{Database, WriteTx, dedupe, outbox, threads};
use crate::harnesses::adapter::{self, HarnessAdapter};
use crate::harnesses::{can_resume, catch_up};
use crate::mapper::MappingState;
use crate::profile::{ProfileSource, Profiles};
use crate::upgrade::Upgrader;

/// Where a Rewind cuts the Thread log.
#[derive(Clone, Debug)]
pub enum RewindPoint {
    /// `thread_rewind`: what comes after this item goes.
    After(ItemId),
    /// `thread_rewind_before`: this message goes, with all that followed from it.
    Before(ItemId),
}

impl RewindPoint {
    fn item_id(&self) -> &ItemId {
        match self {
            Self::After(id) | Self::Before(id) => id,
        }
    }
}

/// Answers a `thread_rewind` request inside a database transaction (`RewindMode::ConversationOnly`).
/// File-inclusive Rewind (`RewindMode::FilesToo`) runs git outside SQLite through
/// [`rewind_with_files`].
pub fn rewind(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    target_item_id: &ItemId,
    mode: RewindMode,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let point = RewindPoint::After(target_item_id.clone());
    rewind_conversation(tx, thread_id, &point, mode, profiles, now)
}

/// Answers a `thread_rewind_before` request inside a database transaction, as [`rewind`] does a
/// `thread_rewind`.
pub fn rewind_before(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    message_id: &ItemId,
    mode: RewindMode,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let point = RewindPoint::Before(message_id.clone());
    rewind_conversation(tx, thread_id, &point, mode, profiles, now)
}

fn rewind_conversation(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    point: &RewindPoint,
    mode: RewindMode,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if mode != RewindMode::ConversationOnly {
        return Ok(refuse(
            ErrorCode::UnsupportedOption,
            "file-inclusive rewind must run through Steady's workspace handler",
        ));
    }
    apply_conversation_rewind(tx, thread_id, point, profiles, now)
}

/// Answers a `thread_rewind` or `thread_rewind_before` request with [`RewindMode::FilesToo`] outside the SQLite write lock:
/// validates workspace exclusivity and checkpoint availability, writes a `pre-rewind` safety ref,
/// restores the target checkpoint (after an item, `start` for a Turn's user message and `end` for
/// any later one; before a message, the `start` of the Turn that it opened), and commits the conversation Rewind—rolling back from `pre-rewind` on any failure.
#[expect(
    clippy::too_many_arguments,
    reason = "file rewind coordinates database, attachment files, clock, profiles, dedupe, and upgrade hold-off"
)]
pub fn rewind_with_files(
    database: &Database,
    attachment_files: &AttachmentFiles,
    thread_id: &ThreadId,
    point: &RewindPoint,
    key: DedupeKey,
    profiles: &ProfileSource,
    clock: &Clock,
    upgrader: &Upgrader,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    // Hold off upgrades for the whole file restore + DB commit so `git` is never cut short;
    // pass `None` to inner git helpers so `hold_off()` is never nested on this thread.
    let _holding_off = upgrader.hold_off();
    let _file_lock = checkpoints::lock_file_rewind();

    if let Some(recorded) = database.write(move |tx| dedupe::current(tx, &key, now))? {
        return Ok(recorded);
    }

    catch_up::check_thread(database, attachment_files, profiles, clock, thread_id)?;

    // Read all SQLite preflight state in one short read transaction without spawning `git`.
    let db_preflight = database.read(|connection| {
        let validated = match validate_rewind_target(connection, thread_id, point)? {
            Ok(validated) => validated,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let own_worktree_id = threads::worktree_id(connection, thread_id)?;
        let other_workspaces = threads::live_other_workspaces(connection, thread_id)?;
        let items = validated.items.as_slice();
        let named = validated.cut.named;
        let target_ref = match point {
            RewindPoint::After(_) => {
                checkpoints::resolve_rewind_checkpoint(connection, thread_id, items, named)?
            }
            RewindPoint::Before(_) => {
                checkpoints::resolve_checkpoint_before(connection, thread_id, items, named)?
            }
        };
        Ok(Ok((
            validated.thread.cwd,
            own_worktree_id,
            other_workspaces,
            target_ref,
        )))
    })?;

    let (cwd, own_worktree_id, other_workspaces, target_ref) = match db_preflight {
        Ok(ready) => ready,
        Err(refusal) => return record_dedupe(database, key, now, refusal),
    };

    // Perform git inspection outside SQLite so no WAL reader connection is held across `git`.
    let work_tree = match checkpoint_git::resolve_work_tree(Path::new(&cwd), None) {
        Ok(Some(wt)) => wt,
        Ok(None) => {
            return record_dedupe(
                database,
                key,
                now,
                refuse(
                    ErrorCode::NotAGitRepository,
                    "cannot rewind files: the Thread's directory isn't inside a git repository",
                ),
            );
        }
        Err(error) => {
            return record_dedupe(database, key, now, refuse(ErrorCode::RewindFailed, &error));
        }
    };
    let safe_others = match checkpoints::check_exclusive_workspace_candidates(
        own_worktree_id,
        &other_workspaces,
        &work_tree,
        None,
    ) {
        Ok(safe) => safe,
        Err(_) => {
            return record_dedupe(
                database,
                key,
                now,
                refuse(
                    ErrorCode::WorkspaceShared,
                    "cannot rewind files while another live Thread shares this workspace",
                ),
            );
        }
    };
    let Some(target_ref) = target_ref else {
        return record_dedupe(
            database,
            key,
            now,
            refuse(
                ErrorCode::CheckpointUnavailable,
                "there is no git checkpoint to restore for that item",
            ),
        );
    };
    match checkpoint_git::ref_commit(&work_tree.top_level, target_ref.as_str(), None) {
        Ok(Some(_)) => {}
        Ok(None) => {
            return record_dedupe(
                database,
                key,
                now,
                refuse(
                    ErrorCode::CheckpointUnavailable,
                    "the checkpoint ref for that item is no longer in git",
                ),
            );
        }
        Err(error) => {
            return record_dedupe(database, key, now, refuse(ErrorCode::RewindFailed, &error));
        }
    }

    let applied = match checkpoint_git::restore_checkpoint(
        &work_tree.top_level,
        thread_id,
        target_ref.as_str(),
        None,
    ) {
        Ok(applied) => applied,
        Err(checkpoint_git::RestoreError::MissingCheckpoint(reason)) => {
            return record_dedupe(
                database,
                key,
                now,
                refuse(ErrorCode::CheckpointUnavailable, &reason),
            );
        }
        Err(error) => {
            return record_dedupe(
                database,
                key,
                now,
                refuse(ErrorCode::RewindFailed, &error.to_string()),
            );
        }
    };

    let current_profiles = profiles.current();
    let thread_id_owned = thread_id.clone();
    let point_owned = point.clone();
    let wt_for_tx = work_tree.clone();
    let committed = database.write(move |tx| {
        dedupe::once(tx, &key, now, |tx| {
            if checkpoints::has_new_workspace_sharer(
                tx,
                &thread_id_owned,
                &wt_for_tx,
                &safe_others,
            )? {
                return Ok(refuse(
                    ErrorCode::WorkspaceShared,
                    "cannot rewind files while another live Thread shares this workspace",
                ));
            }
            apply_conversation_rewind(tx, &thread_id_owned, &point_owned, &current_profiles, now)
        })
    });

    if !matches!(
        committed,
        Ok(Outcome::Result(ResponseBody::ThreadRewound { .. }))
    ) && let Err(rollback_error) = applied.rollback(None)
    {
        tracing::error!(
            %thread_id,
            pre_rewind_ref = %applied.pre_rewind_ref(),
            %rollback_error,
            "cannot roll back workspace after file rewind commit did not succeed"
        );
    }

    committed
}

fn record_dedupe(
    database: &Database,
    key: DedupeKey,
    now: Timestamp,
    outcome: Outcome,
) -> rusqlite::Result<Outcome> {
    database.write(move |tx| dedupe::once(tx, &key, now, |_| Ok(outcome)))
}

struct ValidatedRewindTarget {
    thread: Thread,
    items: stead_protocol::thread_log::Items,
    cut: Cut,
}

/// What a Rewind leaves behind of a Thread log, by the places of the items in it.
struct Cut {
    /// The item that the request names.
    named: usize,
    /// The items that are to be marked as rewound.
    left: BTreeSet<usize>,
    /// The last item that the Thread keeps, if it keeps any.
    last_kept: Option<usize>,
}

impl Cut {
    fn after(items: &[Item], named: usize) -> Self {
        let after = (named + 1..items.len()).filter(|at| items[*at].rewound_by.is_none());
        Self {
            named,
            left: after.collect(),
            last_kept: Some(named),
        }
    }

    fn before(items: &[Item], named: usize) -> Self {
        let turn = items[named].turn_id.as_ref();
        let is_start = |item: &Item| matches!(item.kind, ItemKind::TurnStarted { .. });
        let start_of = |turn: &TurnId| {
            let is_it = |item: &Item| item.turn_id.as_ref() == Some(turn) && is_start(item);
            items.iter().position(is_it)
        };
        let opened = turn.and_then(start_of);
        // Where the Harness says what it took only once its Turn has started, the start goes with
        // the message that it took first.
        let from = opened.filter(|start| {
            *start < named
                && !items[..named].iter().enumerate().any(|(at, item)| {
                    let is_its = item.turn_id.as_ref() == turn;
                    item.scope.is_none()
                        && item.rewound_by.is_none()
                        && matches!(item.kind, ItemKind::UserMessage { .. })
                        && (is_its || at > *start)
                        || is_its && checkpoints::is_agent_work(item)
                })
        });
        let from = from.unwrap_or(named);
        // A Turn that began before the message's goes on in the log after the message, which was
        // sent to the Thread while that Turn ran or was about to.
        let earlier = items[..named]
            .iter()
            .filter_map(|item| item.turn_id.as_ref());
        let started = items[..opened.map_or(named, |start| start.max(named))].iter();
        let started = started.filter(|item| is_start(item));
        let running: HashSet<&TurnId> = earlier
            .chain(started.filter_map(|item| item.turn_id.as_ref()))
            .filter(|other| Some(*other) != turn)
            .filter(|other| {
                opened.is_none_or(|own| start_of(other).is_none_or(|start| start < own))
            })
            .collect();
        // The work of a Subagent goes on with the item that started it.
        let started_by = |item: &Item| match &item.kind {
            ItemKind::SubagentStarted { subagent_id, .. } => Some(subagent_id.clone()),
            _ => None,
        };
        let mut subagents: HashSet<SubagentId> =
            items[..from].iter().filter_map(started_by).collect();
        let mut left = BTreeSet::new();
        for (at, item) in items.iter().enumerate().skip(from) {
            let goes_on = at > named
                && (item.turn_id.as_ref().is_some_and(|it| running.contains(it))
                    || item.scope.as_ref().is_some_and(|it| subagents.contains(it)));
            if goes_on {
                subagents.extend(started_by(item));
            } else if item.rewound_by.is_none() {
                left.insert(at);
            }
        }
        let last_kept = (0..items.len()).rev().find(|at| {
            let item = &items[*at];
            !left.contains(at) && item.rewound_by.is_none() && item.scope.is_none()
        });
        Self {
            named,
            left,
            last_kept,
        }
    }

    /// The items up to the last kept one, without the ones left behind.
    fn kept(&self, items: &[Item]) -> Vec<Item> {
        let end = self.last_kept.map_or(0, |last| last + 1);
        let kept = items[..end].iter().enumerate();
        kept.filter(|(at, _)| !self.left.contains(at))
            .map(|(_, item)| item.clone())
            .collect()
    }
}

fn validate_rewind_target(
    connection: &rusqlite::Connection,
    thread_id: &ThreadId,
    point: &RewindPoint,
) -> rusqlite::Result<Result<ValidatedRewindTarget, Outcome>> {
    let Some(thread) = threads::get(connection, thread_id)? else {
        return Ok(Err(unknown_thread()));
    };
    let mapping = harness_sessions::mapping(connection, thread_id)?;
    if mapping.is_working_visible() || mapping.has_open_requests() {
        return Ok(Err(refuse(
            ErrorCode::ThreadWorking,
            "the Thread is working; interrupt it or wait for it first",
        )));
    }
    let Some((_, items)) = thread_log::snapshot(connection, thread_id)? else {
        return Ok(Err(unknown_thread()));
    };
    let slice = items.as_slice();
    let Some(named) = slice.iter().position(|item| item.id == *point.item_id()) else {
        return Ok(Err(refuse(
            ErrorCode::UnknownItem,
            "there is no such item in the Thread log",
        )));
    };
    let target = &slice[named];
    if target.rewound_by.is_some() {
        return Ok(Err(refuse(
            ErrorCode::InvalidItem,
            "cannot rewind to a rewound item",
        )));
    }
    if target.scope.is_some() {
        return Ok(Err(refuse(
            ErrorCode::InvalidItem,
            "cannot rewind to a Subagent item",
        )));
    }
    let cut = match point {
        RewindPoint::After(_) => Cut::after(slice, named),
        RewindPoint::Before(_) => {
            let is_message = matches!(
                target.kind,
                ItemKind::UserMessage {
                    withdrawn: false,
                    ..
                }
            );
            if !is_message {
                return Ok(Err(refuse(
                    ErrorCode::InvalidItem,
                    "only a message can be rewound to before",
                )));
            }
            Cut::before(slice, named)
        }
    };
    Ok(Ok(ValidatedRewindTarget { thread, items, cut }))
}

fn apply_conversation_rewind(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    point: &RewindPoint,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let ValidatedRewindTarget { thread, items, cut } =
        match validate_rewind_target(tx, thread_id, point)? {
            Ok(validated) => validated,
            Err(refusal) => return Ok(refusal),
        };
    let slice = items.as_slice();
    let kept = cut.kept(slice);
    // With nothing kept, the marker names the message, and it is in that one's session.
    let target = &slice[cut.last_kept.unwrap_or(cut.named)];

    crate::usage_limits::cancel(tx, thread_id, true, now)?;
    harness_sessions::update_mapping(tx, thread_id, MappingState::clear_sticky_state)?;
    threads::set_state(tx, thread_id, ThreadState::Idle)?;
    threads::set_resets_at(tx, thread_id, None)?;
    threads::touch_activity(tx, thread_id, now)?;
    forget_interrupted_turn(tx, thread_id)?;
    crate::notifications::turns::forget(tx, thread_id)?;

    let current_session = harness_sessions::current(tx, thread_id)?;
    let next_session = threads::next_session(tx, thread_id)?;
    let rewind_id = RewindId::new(fresh_id(now)?.to_string());
    let marker_session = current_session.index.max(target.session_index);
    let crosses_session = target.session_index < current_session.index;
    let to_mark_items: Vec<&Item> = cut.left.iter().map(|at| &slice[*at]).collect();
    let stays_in_pending_session = target.session_index > current_session.index
        && match next_session {
            Some(SessionStart::Fresh) => kept.iter().any(|item| {
                item.rewound_by.is_none()
                    && item.scope.is_none()
                    && item.session_index > current_session.index
                    && matches!(item.kind, ItemKind::FreshSession)
            }),
            Some(SessionStart::Handoff { .. }) => to_mark_items
                .iter()
                .all(|item| item.session_index > current_session.index),
            _ => false,
        };
    let to_mark: Vec<ItemId> = to_mark_items.iter().map(|item| item.id.clone()).collect();
    let target_item_id = &target.id;

    add_item(
        tx,
        thread_id,
        marker_session,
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
    let remaining = u64::try_from(crate::titles::eligible_user_messages(tx, thread_id)?.len())
        .unwrap_or(u64::MAX);
    threads::clamp_title_checked_count(tx, thread_id, remaining)?;
    if !to_mark.is_empty() {
        threads::set_title_pending(tx, thread_id, None)?;
    }

    if (!to_mark.is_empty() && !stays_in_pending_session) || crosses_session {
        if let Some(delivered) = &current_session.prompt_instructions
            && (crosses_session
                || delivered
                    .item_id
                    .as_ref()
                    .is_none_or(|id| to_mark.contains(id)))
        {
            harness_sessions::set_prompt_instructions(tx, thread_id, None)?;
        }
        // Supersede any queued Rewind command from an earlier `thread_rewind` before pushing a new
        // native Rewind or falling back to a Handoff session.
        outbox::remove_rewinds(tx, thread_id)?;
        harness_sessions::set_suggested_reply(tx, thread_id, None)?;
        // When a cancelled scheduled-resume probe is still unwinding on the live process, fall
        // back to a Rewind Handoff instead of racing `RewindTo` against the unwinding probe.
        let probe_unwinding = harness_sessions::mapping(tx, thread_id)?.has_scheduled_resume();
        let native = match kept.len().checked_sub(1) {
            Some(last) if !probe_unwinding => plan_native_rewind(
                &thread,
                &current_session,
                next_session.is_some(),
                &kept,
                last,
                profiles,
            ),
            _ => None,
        };
        let archived = threads::is_archived(tx, thread_id)?;
        match native {
            Some(NativeRewind::Claude { anchor, item_id }) => {
                if let Some(compacted_seq) = current_session.instructions_compacted_at_seq
                    && thread_log::created_seq(tx, thread_id, &item_id)?
                        .is_none_or(|seq| seq <= compacted_seq)
                {
                    harness_sessions::set_instructions_fingerprint(tx, thread_id, None)?;
                }
                // Keep `last_anchor` at the disk tip so external catch-up stays quiet until
                // another program actually writes past it.
                harness_sessions::set_pending_rewind(tx, thread_id, Some(&anchor))?;
                if current_session.process.is_some() && !archived {
                    let command =
                        Command::new(fresh_command_id(now)?, CommandBody::RewindTo { anchor });
                    outbox::push(tx, thread_id, &command)?;
                }
            }
            Some(NativeRewind::Command(anchor)) if !archived => {
                let command =
                    Command::new(fresh_command_id(now)?, CommandBody::RewindTo { anchor });
                outbox::push(tx, thread_id, &command)?;
            }
            Some(NativeRewind::Command(_)) | None => {
                harness_sessions::set_pending_rewind(tx, thread_id, None)?;
                // A Rewind to before a message can leave nothing to hand off.
                let has_context = matches!(point, RewindPoint::After(_)) || has_context(&kept);
                let start = if has_context {
                    SessionStart::Handoff {
                        reason: HandoffReason::Rewind,
                    }
                } else {
                    SessionStart::Fresh
                };
                leave_session(tx, thread_id, start, now)?;
            }
        }
    }

    index::publish(tx, thread_id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadRewound { rewind_id }))
}

/// Whether the agent has anything to be told of the `kept` items: something was said or done
/// since the last Fresh session among them.
fn has_context(kept: &[Item]) -> bool {
    let kept = kept.iter().rev();
    let own = kept.filter(|item| item.scope.is_none() && item.rewound_by.is_none());
    let mut since = own.take_while(|item| !matches!(item.kind, ItemKind::FreshSession));
    since.any(|item| is_conversation_item(&item.kind))
}

enum NativeRewind {
    /// Persist `pending_rewind`, and tell the running Claude process (if any) via `RewindTo`.
    Claude { anchor: Anchor, item_id: ItemId },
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
            let (item, anchor) =
                resolve_anchor_item(items, target_pos, session.index, AnchorKind::ClaudeUuid)?;
            Some(NativeRewind::Claude {
                anchor,
                item_id: item.id.clone(),
            })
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    use stead_harness::{ClaudeAdapter, NativeSessionId};
    use stead_holder::paths::{HolderId, HolderPaths};
    use stead_protocol::thread::ThreadOptions;
    use stead_protocol::thread_log::{
        ItemStatus, Origin, SubagentId, TurnCause, TurnId, TurnOutcome,
    };

    use super::*;
    use crate::database::harness_sessions::SessionProcess;
    use crate::database::holders::{self, Holder, HolderKind, HolderOwner, HolderState};
    use crate::database::{Database, MIGRATIONS};
    use crate::handoff;
    use crate::harnesses::replacement::RunsWith;
    use crate::profile::ProfileSource;
    use crate::settings::files::SettingsFiles;
    use crate::settings::registry;
    use crate::settings::watch::Watcher;
    use crate::threads::{self as requests, NewThread};

    struct Fixture {
        dir: PathBuf,
        database: Database,
        profiles: ProfileSource,
        _watcher: Watcher,
        thread_id: ThreadId,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn at(millis: i64) -> Timestamp {
        Timestamp::from_unix_millis(millis).unwrap()
    }

    fn create_entry(
        now: Timestamp,
        turn_id: Option<&str>,
        id: &str,
        session_index: u32,
        kind: ItemKind,
    ) -> NewEntry {
        NewEntry {
            timestamp: now,
            turn_id: turn_id.map(TurnId::new),
            body: EntryBody::Create {
                item: Item {
                    id: ItemId::new(id),
                    turn_id: None,
                    scope: None,
                    session_index,
                    anchor: None,
                    origin: Origin::Live,
                    rewound_by: None,
                    resolution: None,
                    kind,
                },
            },
        }
    }

    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir()
                .join(format!("stead-rewind-{}", crate::random::uuid().unwrap()));
            fs::create_dir_all(&dir).unwrap();
            let config_path = dir.join("steady.toml");
            fs::write(
                &config_path,
                format!(
                    "[profiles.prof_a]\nharness = \"claude\"\nhome = \"{}\"\n\n\
                     [profiles.prof_b]\nharness = \"claude\"\nhome = \"{}\"\n\n\
                     [profiles.prof_c]\nharness = \"claude\"\nhome = \"{}\"\n\n\
                     [profiles.pi_prof]\nharness = \"pi\"\nhome = \"{}\"\n",
                    dir.join("home-a").display(),
                    dir.join("home-b").display(),
                    dir.join("home-c").display(),
                    dir.join("home-pi").display(),
                ),
            )
            .unwrap();
            let database = Database::open(
                &dir.join("steady.db"),
                &dir.join("progress"),
                MIGRATIONS,
                at(0),
                |_| (),
            )
            .unwrap();
            let files = Arc::new(SettingsFiles::new(
                config_path,
                dir.join("secrets.json"),
                registry(),
            ));
            let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
            let profiles = ProfileSource {
                settings: watcher.settings().clone(),
                files,
                variables: Arc::new(|name| (name == "HOME").then(|| "/home/dev".into())),
            };
            let current = profiles.current();
            let created = database
                .write(move |tx| {
                    requests::create(
                        tx,
                        NewThread {
                            cwd: "/".to_owned(),
                            options: ThreadOptions {
                                profile: Some("prof_a".to_owned()),
                                ..ThreadOptions::default()
                            },
                            ..NewThread::default()
                        },
                        None,
                        &current,
                        at(1_000),
                    )
                })
                .unwrap();
            let Outcome::Result(ResponseBody::ThreadCreated { thread }) = created else {
                panic!("the Thread wasn't created: {created:?}");
            };
            Self {
                dir,
                database,
                profiles,
                _watcher: watcher,
                thread_id: thread.id,
            }
        }

        fn seed_turn_one_with_process(&self) {
            let thread_id = self.thread_id.clone();
            let profiles = self.profiles.current();
            let holder_id = HolderId::new("01JFQ0000000000000000000RW").unwrap();
            let paths = HolderPaths::from_dirs(&self.dir, &self.dir, &holder_id);
            self.database
                .write(move |tx| {
                    let thread = threads::get(tx, &thread_id)?.unwrap();
                    let profile = profiles.find(&thread.profile).unwrap();
                    let session_id = NativeSessionId::new("sess-0");
                    holders::insert(
                        tx,
                        &Holder {
                            id: holder_id.clone(),
                            kind: HolderKind::Pipe,
                            owner: HolderOwner::Thread(thread_id.clone()),
                            paths,
                            pid: None,
                            protocol_version: None,
                            state: HolderState::Running,
                            cursor: 0,
                        },
                    )?;
                    let adapter =
                        HarnessAdapter::Claude(Box::new(ClaudeAdapter::new(session_id.clone())));
                    let process = SessionProcess {
                        holder_id,
                        adapter_state: adapter.save_state().unwrap(),
                        runs_with: Some(RunsWith::of(&thread, &profile)),
                        stale: false,
                        replace_now: false,
                    };
                    let key = profiles.continuation_key(&profile);
                    harness_sessions::start_process(
                        tx,
                        &thread_id,
                        Some(&session_id),
                        &key,
                        &process,
                    )?;
                    harness_sessions::set_resumable(tx, &thread_id)?;
                    for entry in [
                        create_entry(
                            at(1_100),
                            Some("t1"),
                            "s0-u",
                            0,
                            ItemKind::UserMessage {
                                text: "Remember alpha".to_owned(),
                                attachments: Vec::new(),
                                withdrawn: false,
                                sender: None,
                            },
                        ),
                        create_entry(
                            at(1_200),
                            Some("t1"),
                            "s0-ts",
                            0,
                            ItemKind::TurnStarted {
                                cause: TurnCause::Message,
                            },
                        ),
                        create_entry(
                            at(1_300),
                            Some("t1"),
                            "s0-a",
                            0,
                            ItemKind::AssistantMessage {
                                text: "Alpha noted".to_owned(),
                            },
                        ),
                        create_entry(
                            at(1_400),
                            Some("t1"),
                            "s0-tf",
                            0,
                            ItemKind::TurnFinished {
                                outcome: TurnOutcome::Completed,
                            },
                        ),
                    ] {
                        thread_log::append(tx, &thread_id, entry)?;
                    }
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn rewind_past_empty_harness_session_starts_rewind_handoff() {
        let fixture = Fixture::new();
        fixture.seed_turn_one_with_process();

        // Harness moves on its own to an empty Session 1 (`SessionStart::Harness`), writing no
        // log items on Session 1 (e.g. Claude `/clear` or pi extension switch between Turns).
        fixture
            .database
            .write({
                let thread_id = fixture.thread_id.clone();
                move |tx| {
                    let next_mapping =
                        harness_sessions::mapping(tx, &thread_id)?.into_next_session();
                    harness_sessions::follow(
                        tx,
                        &thread_id,
                        &NativeSessionId::new("sess-1"),
                        false,
                    )?;
                    harness_sessions::set_mapping(tx, &thread_id, &next_mapping)
                }
            })
            .unwrap();

        let current = fixture
            .database
            .read(|c| harness_sessions::current(c, &fixture.thread_id))
            .unwrap();
        assert_eq!(current.index, 1);
        assert_eq!(current.start, Some(SessionStart::Harness));

        // Rewind to the last item of Session 0 (`s0-tf`): `to_mark` is empty, but the target
        // crosses back from Session 1 to Session 0, so Steady must schedule a Rewind Handoff.
        let outcome = fixture
            .database
            .write({
                let thread_id = fixture.thread_id.clone();
                let profiles = fixture.profiles.current();
                move |tx| {
                    rewind(
                        tx,
                        &thread_id,
                        &ItemId::new("s0-tf"),
                        RewindMode::ConversationOnly,
                        &profiles,
                        at(2_000),
                    )
                }
            })
            .unwrap();
        let Outcome::Result(ResponseBody::ThreadRewound { rewind_id }) = outcome else {
            panic!("expected ThreadRewound, got {outcome:?}");
        };

        assert_eq!(
            fixture
                .database
                .read(|c| threads::next_session(c, &fixture.thread_id))
                .unwrap(),
            Some(SessionStart::Handoff {
                reason: HandoffReason::Rewind,
            })
        );

        // Once the process exits and Session 2 begins, its Handoff digest must carry Session 0's
        // conversation past the rewound empty `SessionStart::Harness` session.
        fixture
            .database
            .write({
                let thread_id = fixture.thread_id.clone();
                move |tx| {
                    harness_sessions::end_process(tx, &thread_id)?;
                    handoff::start_next_session(tx, &thread_id, at(2_500))
                }
            })
            .unwrap();
        let session2 = fixture
            .database
            .read(|c| harness_sessions::current(c, &fixture.thread_id))
            .unwrap();
        assert_eq!(session2.index, 2);
        assert_eq!(
            session2.start,
            Some(SessionStart::Handoff {
                reason: HandoffReason::Rewind,
            })
        );
        let (_, items) = fixture
            .database
            .read(|c| thread_log::snapshot(c, &fixture.thread_id))
            .unwrap()
            .unwrap();
        let slice = items.as_slice();
        let rewind_item = slice
            .iter()
            .find(|item| matches!(&item.kind, ItemKind::Rewind { rewind_id: id, .. } if *id == rewind_id))
            .expect("rewind marker written");
        assert_eq!(rewind_item.session_index, 1);
        let handoff_item = slice
            .iter()
            .find_map(|item| match &item.kind {
                ItemKind::Handoff {
                    from_session_index,
                    to_session_index,
                    reason,
                    digest_tokens,
                } => Some((
                    *from_session_index,
                    *to_session_index,
                    *reason,
                    *digest_tokens,
                )),
                _ => None,
            })
            .expect("handoff item written");
        assert_eq!(handoff_item.0, Some(1));
        assert_eq!(handoff_item.1, 2);
        assert_eq!(handoff_item.2, HandoffReason::Rewind);
        assert!(
            handoff_item.3 > 0,
            "handoff digest must include Session 0 history"
        );
    }

    #[test]
    fn rewind_to_pending_fresh_session_preserves_fresh_and_session_index() {
        let fixture = Fixture::new();
        fixture.seed_turn_one_with_process();

        // While idle P0 is still exiting on Session 0, start a Fresh session (appending `fs1` on
        // Session 1) and switch profile (appending `pc1` on Session 1).
        let fresh = fixture
            .database
            .write({
                let thread_id = fixture.thread_id.clone();
                let profiles = fixture.profiles.current();
                move |tx| requests::start_fresh_session(tx, &thread_id, None, &profiles, at(2_000))
            })
            .unwrap();
        assert!(matches!(fresh, Outcome::Result(_)));
        let switched = fixture
            .database
            .write({
                let thread_id = fixture.thread_id.clone();
                let profiles = fixture.profiles.current();
                move |tx| {
                    requests::set_options(
                        tx,
                        &thread_id,
                        ThreadOptions {
                            profile: Some("prof_b".to_owned()),
                            ..ThreadOptions::default()
                        },
                        None,
                        &profiles,
                        at(2_100),
                    )
                }
            })
            .unwrap();
        assert!(matches!(switched, Outcome::Result(_)));

        let (_, items) = fixture
            .database
            .read(|c| thread_log::snapshot(c, &fixture.thread_id))
            .unwrap()
            .unwrap();
        let fs_id = items
            .as_slice()
            .iter()
            .find(|item| matches!(item.kind, ItemKind::FreshSession))
            .expect("fresh_session item")
            .id
            .clone();
        let pc_id = items
            .as_slice()
            .iter()
            .find(|item| matches!(item.kind, ItemKind::ProfileChanged { .. }))
            .expect("profile_changed item")
            .id
            .clone();

        // Rewind to `fs1` before P0 exits: `pc1` is marked rewound, the `Rewind` marker lands on
        // Session 1 (not Session 0), and `next_session` stays `SessionStart::Fresh`.
        let outcome = fixture
            .database
            .write({
                let thread_id = fixture.thread_id.clone();
                let profiles = fixture.profiles.current();
                let fs_id = fs_id.clone();
                move |tx| {
                    rewind(
                        tx,
                        &thread_id,
                        &fs_id,
                        RewindMode::ConversationOnly,
                        &profiles,
                        at(2_200),
                    )
                }
            })
            .unwrap();
        let Outcome::Result(ResponseBody::ThreadRewound { rewind_id }) = outcome else {
            panic!("expected ThreadRewound, got {outcome:?}");
        };
        assert_eq!(
            fixture
                .database
                .read(|c| threads::next_session(c, &fixture.thread_id))
                .unwrap(),
            Some(SessionStart::Fresh)
        );

        // Once P0 exits, Session 1 starts as `Fresh` with no spurious `Handoff` item.
        fixture
            .database
            .write({
                let thread_id = fixture.thread_id.clone();
                move |tx| {
                    harness_sessions::end_process(tx, &thread_id)?;
                    handoff::start_next_session(tx, &thread_id, at(2_500))
                }
            })
            .unwrap();
        let session1 = fixture
            .database
            .read(|c| harness_sessions::current(c, &fixture.thread_id))
            .unwrap();
        assert_eq!(session1.index, 1);
        assert_eq!(session1.start, Some(SessionStart::Fresh));

        let (_, items) = fixture
            .database
            .read(|c| thread_log::snapshot(c, &fixture.thread_id))
            .unwrap()
            .unwrap();
        let slice = items.as_slice();
        let pc_item = slice.iter().find(|item| item.id == pc_id).unwrap();
        assert_eq!(pc_item.rewound_by.as_ref(), Some(&rewind_id));
        let rewind_item = slice
            .iter()
            .find(|item| matches!(&item.kind, ItemKind::Rewind { rewind_id: id, .. } if *id == rewind_id))
            .unwrap();
        assert_eq!(rewind_item.session_index, 1);
        assert!(
            !slice
                .iter()
                .any(|item| matches!(item.kind, ItemKind::Handoff { .. })),
            "must not emit a spurious Handoff item for a pending Fresh session: {slice:?}"
        );
    }

    #[test]
    fn rewind_before_pending_fresh_session_item_switches_to_rewind_handoff() {
        let fixture = Fixture::new();
        fixture.seed_turn_one_with_process();

        // While P0 is exiting on Session 0: switch `prof_a -> prof_b` (appending `pc1` at Session
        // 1), then request a Fresh session (appending `fs1` at Session 1).
        fixture
            .database
            .write({
                let thread_id = fixture.thread_id.clone();
                let profiles = fixture.profiles.current();
                move |tx| {
                    requests::set_options(
                        tx,
                        &thread_id,
                        ThreadOptions {
                            profile: Some("prof_b".to_owned()),
                            ..ThreadOptions::default()
                        },
                        None,
                        &profiles,
                        at(2_000),
                    )
                }
            })
            .unwrap();
        fixture
            .database
            .write({
                let thread_id = fixture.thread_id.clone();
                let profiles = fixture.profiles.current();
                move |tx| requests::start_fresh_session(tx, &thread_id, None, &profiles, at(2_100))
            })
            .unwrap();

        let (_, items) = fixture
            .database
            .read(|c| thread_log::snapshot(c, &fixture.thread_id))
            .unwrap()
            .unwrap();
        let pc_id = items
            .as_slice()
            .iter()
            .find(|item| matches!(item.kind, ItemKind::ProfileChanged { .. }))
            .expect("profile_changed item")
            .id
            .clone();

        // Rewinding to `pc1` marks `fs1` rewound even though `pc1` is already on Session 1;
        // `next_session` must switch from `Fresh` to `Handoff { Rewind }` so Session 0 is kept.
        let outcome = fixture
            .database
            .write({
                let thread_id = fixture.thread_id.clone();
                let profiles = fixture.profiles.current();
                move |tx| {
                    rewind(
                        tx,
                        &thread_id,
                        &pc_id,
                        RewindMode::ConversationOnly,
                        &profiles,
                        at(2_200),
                    )
                }
            })
            .unwrap();
        assert!(matches!(
            outcome,
            Outcome::Result(ResponseBody::ThreadRewound { .. })
        ));
        assert_eq!(
            fixture
                .database
                .read(|c| threads::next_session(c, &fixture.thread_id))
                .unwrap(),
            Some(SessionStart::Handoff {
                reason: HandoffReason::Rewind,
            })
        );
    }

    #[test]
    fn rewind_within_pending_profile_switch_preserves_profile_switch() {
        let fixture = Fixture::new();
        fixture.seed_turn_one_with_process();

        // Switch `prof_a -> prof_b` (`pc1` on Session 1, `ProfileSwitch`) then `prof_b -> prof_c`
        // (`pc2` on Session 1, still `ProfileSwitch`) before P0 exits.
        for (profile, ts) in [("prof_b", 2_000), ("prof_c", 2_100)] {
            let res = fixture
                .database
                .write({
                    let thread_id = fixture.thread_id.clone();
                    let profiles = fixture.profiles.current();
                    move |tx| {
                        requests::set_options(
                            tx,
                            &thread_id,
                            ThreadOptions {
                                profile: Some(profile.to_owned()),
                                ..ThreadOptions::default()
                            },
                            None,
                            &profiles,
                            at(ts),
                        )
                    }
                })
                .unwrap();
            assert!(matches!(res, Outcome::Result(_)));
        }

        let (_, items) = fixture
            .database
            .read(|c| thread_log::snapshot(c, &fixture.thread_id))
            .unwrap()
            .unwrap();
        let pc1_id = items
            .as_slice()
            .iter()
            .find(|item| matches!(item.kind, ItemKind::ProfileChanged { .. }))
            .expect("first profile_changed item")
            .id
            .clone();

        // Rewinding to `pc1` only marks `pc2` (also on pending Session 1), so Session 0 is
        // untouched and `next_session` stays `ProfileSwitch`.
        let outcome = fixture
            .database
            .write({
                let thread_id = fixture.thread_id.clone();
                let profiles = fixture.profiles.current();
                move |tx| {
                    rewind(
                        tx,
                        &thread_id,
                        &pc1_id,
                        RewindMode::ConversationOnly,
                        &profiles,
                        at(2_200),
                    )
                }
            })
            .unwrap();
        assert!(matches!(
            outcome,
            Outcome::Result(ResponseBody::ThreadRewound { .. })
        ));
        assert_eq!(
            fixture
                .database
                .read(|c| threads::next_session(c, &fixture.thread_id))
                .unwrap(),
            Some(SessionStart::Handoff {
                reason: HandoffReason::ProfileSwitch,
            })
        );
    }

    fn create_anchored_entry(
        now: Timestamp,
        turn_id: Option<&str>,
        id: &str,
        session_index: u32,
        anchor: &str,
        kind: ItemKind,
    ) -> NewEntry {
        NewEntry {
            timestamp: now,
            turn_id: turn_id.map(TurnId::new),
            body: EntryBody::Create {
                item: Item {
                    id: ItemId::new(id),
                    turn_id: None,
                    scope: None,
                    session_index,
                    anchor: Some(stead_protocol::thread_log::HarnessAnchor::new(anchor)),
                    origin: Origin::Live,
                    rewound_by: None,
                    resolution: None,
                    kind,
                },
            },
        }
    }

    #[test]
    fn rewind_on_stopping_archived_pi_thread_falls_back_to_handoff_without_outbox_command() {
        let fixture = Fixture::new();
        let created = fixture
            .database
            .write({
                let profiles = fixture.profiles.current();
                move |tx| {
                    requests::create(
                        tx,
                        NewThread {
                            cwd: "/".to_owned(),
                            options: ThreadOptions {
                                profile: Some("pi_prof".to_owned()),
                                ..ThreadOptions::default()
                            },
                            ..NewThread::default()
                        },
                        None,
                        &profiles,
                        at(1_000),
                    )
                }
            })
            .unwrap();
        let Outcome::Result(ResponseBody::ThreadCreated { thread }) = created else {
            panic!("expected ThreadCreated, got {created:?}");
        };
        let thread_id = thread.id;
        let holder_id = HolderId::new("01JFQ0000000000000000000P1").unwrap();
        let paths = HolderPaths::from_dirs(&fixture.dir, &fixture.dir, &holder_id);

        fixture
            .database
            .write({
                let thread_id = thread_id.clone();
                let profiles = fixture.profiles.current();
                move |tx| {
                    let thread = threads::get(tx, &thread_id)?.unwrap();
                    let profile = profiles.find(&thread.profile).unwrap();
                    let session_id = NativeSessionId::new("pi-sess-0");
                    holders::insert(
                        tx,
                        &Holder {
                            id: holder_id.clone(),
                            kind: HolderKind::Pipe,
                            owner: HolderOwner::Thread(thread_id.clone()),
                            paths,
                            pid: None,
                            protocol_version: None,
                            state: HolderState::Running,
                            cursor: 0,
                        },
                    )?;
                    let adapter = HarnessAdapter::Pi(Box::new(stead_harness::PiAdapter::new(
                        stead_harness::launch::HeadlessSession::Resume {
                            session_id: session_id.clone(),
                        },
                    )));
                    let process = SessionProcess {
                        holder_id,
                        adapter_state: adapter.save_state().unwrap(),
                        runs_with: Some(RunsWith::of(&thread, &profile)),
                        stale: false,
                        replace_now: false,
                    };
                    let key = profiles.continuation_key(&profile);
                    harness_sessions::start_process(
                        tx,
                        &thread_id,
                        Some(&session_id),
                        &key,
                        &process,
                    )?;
                    harness_sessions::set_resumable(tx, &thread_id)?;
                    for entry in [
                        create_anchored_entry(
                            at(1_100),
                            Some("t1"),
                            "t1-u",
                            0,
                            "e1-u",
                            ItemKind::UserMessage {
                                text: "First".to_owned(),
                                attachments: Vec::new(),
                                withdrawn: false,
                                sender: None,
                            },
                        ),
                        create_anchored_entry(
                            at(1_200),
                            Some("t1"),
                            "t1-a",
                            0,
                            "e1-a",
                            ItemKind::AssistantMessage {
                                text: "Reply 1".to_owned(),
                            },
                        ),
                        create_anchored_entry(
                            at(1_300),
                            Some("t2"),
                            "t2-u",
                            0,
                            "e2-u",
                            ItemKind::UserMessage {
                                text: "Second".to_owned(),
                                attachments: Vec::new(),
                                withdrawn: false,
                                sender: None,
                            },
                        ),
                        create_anchored_entry(
                            at(1_400),
                            Some("t2"),
                            "t2-a",
                            0,
                            "e2-a",
                            ItemKind::AssistantMessage {
                                text: "Reply 2".to_owned(),
                            },
                        ),
                    ] {
                        thread_log::append(tx, &thread_id, entry)?;
                    }
                    // Archive while the live Pi process is still stopping (`process.is_some()`).
                    let archived =
                        super::super::lifecycle::archive(tx, &thread_id, &profiles, at(2_000))?;
                    assert_eq!(archived, Outcome::Result(ResponseBody::ThreadArchived));
                    assert!(threads::is_archived(tx, &thread_id)?);
                    assert!(harness_sessions::mapping(tx, &thread_id)?.is_stopping());
                    assert!(harness_sessions::current(tx, &thread_id)?.process.is_some());

                    // Rewinding during the teardown window must fall back to a Rewind Handoff
                    // and never push `RewindTo` to the outbox.
                    let outcome = rewind(
                        tx,
                        &thread_id,
                        &ItemId::new("t1-a"),
                        RewindMode::ConversationOnly,
                        &profiles,
                        at(2_100),
                    )?;
                    assert!(matches!(
                        outcome,
                        Outcome::Result(ResponseBody::ThreadRewound { .. })
                    ));
                    Ok(())
                }
            })
            .unwrap();

        assert!(
            fixture
                .database
                .read(|c| outbox::unsent(c, &thread_id))
                .unwrap()
                .is_empty(),
            "archived stopping Pi Thread must not queue RewindTo in outbox"
        );
        assert!(
            !fixture
                .database
                .read(|c| outbox::wants_process(c, &thread_id))
                .unwrap()
        );
        assert_eq!(
            fixture
                .database
                .read(|c| threads::next_session(c, &thread_id))
                .unwrap(),
            Some(SessionStart::Handoff {
                reason: HandoffReason::Rewind,
            })
        );

        // Once the stopping holder exits, Session 1 begins as a Rewind Handoff with no process or
        // queued commands.
        fixture
            .database
            .write({
                let thread_id = thread_id.clone();
                move |tx| {
                    harness_sessions::end_process(tx, &thread_id)?;
                    handoff::start_next_session(tx, &thread_id, at(2_500))
                }
            })
            .unwrap();
        let session = fixture
            .database
            .read(|c| harness_sessions::current(c, &thread_id))
            .unwrap();
        assert_eq!(session.index, 1);
        assert_eq!(
            session.start,
            Some(SessionStart::Handoff {
                reason: HandoffReason::Rewind,
            })
        );
        assert!(session.process.is_none());
        assert!(
            fixture
                .database
                .read(|c| outbox::unsent(c, &thread_id))
                .unwrap()
                .is_empty()
        );
        assert!(
            !fixture
                .database
                .read(|c| outbox::wants_process(c, &thread_id))
                .unwrap()
        );
    }

    #[test]
    fn rewind_on_stopping_archived_claude_thread_sets_pending_rewind_without_outbox_command() {
        let fixture = Fixture::new();
        fixture.seed_turn_one_with_process();
        let thread_id = fixture.thread_id.clone();

        fixture
            .database
            .write({
                let thread_id = thread_id.clone();
                let profiles = fixture.profiles.current();
                move |tx| {
                    for entry in [
                        create_anchored_entry(
                            at(1_500),
                            Some("t2"),
                            "t2-u",
                            0,
                            "claude-u2",
                            ItemKind::UserMessage {
                                text: "Second".to_owned(),
                                attachments: Vec::new(),
                                withdrawn: false,
                                sender: None,
                            },
                        ),
                        create_anchored_entry(
                            at(1_600),
                            Some("t2"),
                            "t2-a",
                            0,
                            "claude-a2",
                            ItemKind::AssistantMessage {
                                text: "Reply 2".to_owned(),
                            },
                        ),
                        create_anchored_entry(
                            at(1_700),
                            Some("t3"),
                            "t3-u",
                            0,
                            "claude-u3",
                            ItemKind::UserMessage {
                                text: "Third".to_owned(),
                                attachments: Vec::new(),
                                withdrawn: false,
                                sender: None,
                            },
                        ),
                    ] {
                        thread_log::append(tx, &thread_id, entry)?;
                    }
                    let archived =
                        super::super::lifecycle::archive(tx, &thread_id, &profiles, at(2_000))?;
                    assert_eq!(archived, Outcome::Result(ResponseBody::ThreadArchived));
                    assert!(threads::is_archived(tx, &thread_id)?);
                    assert!(harness_sessions::mapping(tx, &thread_id)?.is_stopping());
                    assert!(harness_sessions::current(tx, &thread_id)?.process.is_some());
                    harness_sessions::set_suggested_reply(tx, &thread_id, Some("Rewound reply"))?;
                    index::publish(tx, &thread_id, &profiles, at(2_050))?;
                    let before = crate::database::environment_index::get(
                        tx,
                        stead_protocol::thread::THREAD_RECORD_KIND,
                        thread_id.as_str(),
                    )?
                    .expect("published thread index record");
                    assert_eq!(before["suggested_reply"], "Rewound reply");

                    let outcome = rewind(
                        tx,
                        &thread_id,
                        &ItemId::new("t2-a"),
                        RewindMode::ConversationOnly,
                        &profiles,
                        at(2_100),
                    )?;
                    assert!(matches!(
                        outcome,
                        Outcome::Result(ResponseBody::ThreadRewound { .. })
                    ));
                    Ok(())
                }
            })
            .unwrap();

        let session = fixture
            .database
            .read(|c| harness_sessions::current(c, &thread_id))
            .unwrap();
        assert_eq!(
            session.pending_rewind,
            Some(Anchor::claude_uuid("claude-a2"))
        );
        assert_eq!(session.suggested_reply, None);
        let tid = thread_id.clone();
        let rec = fixture
            .database
            .read(move |c| {
                crate::database::environment_index::get(
                    c,
                    stead_protocol::thread::THREAD_RECORD_KIND,
                    tid.as_str(),
                )
            })
            .unwrap()
            .expect("thread index record");
        assert!(
            rec.get("suggested_reply").is_none(),
            "native Claude rewind must clear suggested_reply from index record: {rec}"
        );
        assert!(
            fixture
                .database
                .read(|c| outbox::unsent(c, &thread_id))
                .unwrap()
                .is_empty(),
            "archived stopping Claude Thread must not queue RewindTo in outbox"
        );
        assert!(
            !fixture
                .database
                .read(|c| outbox::wants_process(c, &thread_id))
                .unwrap()
        );
    }

    /// Which items a `thread_rewind_before` of `message` leaves behind.
    fn left_before(items: &[Item], message: &str) -> Vec<String> {
        let named = items.iter().position(|item| item.id.as_str() == message);
        let cut = Cut::before(items, named.unwrap());
        cut.left
            .iter()
            .map(|at| items[*at].id.to_string())
            .collect()
    }

    fn logged(id: &str, turn: Option<&str>, kind: ItemKind) -> Item {
        let EntryBody::Create { mut item } = create_entry(at(0), None, id, 0, kind).body else {
            unreachable!("an item is created");
        };
        item.turn_id = turn.map(TurnId::new);
        item
    }

    #[test]
    fn a_rewind_before_a_message_keeps_the_turns_that_ran_already() {
        let message = |id, turn| {
            let kind = ItemKind::UserMessage {
                text: String::new(),
                attachments: Vec::new(),
                withdrawn: false,
                sender: None,
            };
            logged(id, turn, kind)
        };
        let start = |id, turn| {
            let kind = ItemKind::TurnStarted {
                cause: TurnCause::Message,
            };
            logged(id, Some(turn), kind)
        };
        let reply = |id, turn| {
            let kind = ItemKind::AssistantMessage {
                text: String::new(),
            };
            logged(id, Some(turn), kind)
        };

        // `b` was sent before the Turn of `a` had started, and the next Turn took it.
        let sent_early = [
            message("a", Some("t1")),
            message("b", Some("t2")),
            start("ts1", "t1"),
            reply("r1", "t1"),
            start("ts2", "t2"),
            reply("r2", "t2"),
        ];
        assert_eq!(left_before(&sent_early, "b"), ["b", "ts2", "r2"]);

        // `b` steered the Turn that `a` opened before it had done anything.
        let steered = [
            message("a", Some("t1")),
            start("ts1", "t1"),
            message("b", Some("t1")),
        ];
        assert_eq!(left_before(&steered, "b"), ["b"]);

        // The Harness started the Turn before it said what it took.
        let echoed = [
            start("ts1", "t1"),
            message("a", Some("t1")),
            message("b", Some("t1")),
        ];
        assert_eq!(left_before(&echoed, "a"), ["ts1", "a", "b"]);
        assert_eq!(left_before(&echoed, "b"), ["b"]);

        // A Subagent of a Turn that ran already goes on with it.
        let subagent = ItemKind::SubagentStarted {
            subagent_id: SubagentId::new("s"),
            description: String::new(),
            harness_ids: Vec::new(),
            model: None,
            prompt: None,
            status: ItemStatus::InProgress,
        };
        let mut of_subagent = reply("sr", "t1");
        of_subagent.turn_id = None;
        of_subagent.scope = Some(SubagentId::new("s"));
        let delegating = [
            message("a", Some("t1")),
            start("ts1", "t1"),
            logged("sub", Some("t1"), subagent),
            message("b", Some("t2")),
            of_subagent,
            start("ts2", "t2"),
        ];
        assert_eq!(left_before(&delegating, "b"), ["b", "ts2"]);
    }
}
