//! What a Step changes outside its Run. The changes are kept until the Step ends, and commit in the
//! same transaction as its result. One that `onEnd` makes outside a Step commits at once.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::controls::{
    Cancel, CancelTransition, NewestWorkflow, cancel_run, put_new_run, transition_cancel_state,
};
use crate::journal::{ConcurrencyPlace, JournalStore, StoreEntry};
use crate::queues::merge_wake;
use crate::run::{MAX_RUNS_LIMIT, Run, RunId, RunState, RunsFilter, cmp_runs_newest_first};

/// Optimistic concurrency version of a Store entry in the journal.
///
/// Pairing `exists` with monotonic `store_revision` makes every live and deleted state in a key's
/// lifetime unique, preventing ABA matches across delete-and-recreate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EntryVersion {
    pub(crate) exists: bool,
    pub(crate) revision: u64,
}

/// One change.
#[derive(Clone)]
pub(crate) enum StepWrite {
    SetEntry {
        key: String,
        value: Value,
        expected: Option<EntryVersion>,
    },
    RemoveEntry {
        key: String,
    },
    /// Starts a Run whose key was free when the Step asked for it.
    Start {
        run: Box<Run>,
        target: Box<NewestWorkflow>,
    },
    Cancel {
        run: RunId,
        reason: String,
    },
}

/// What a Step that made `writes` reads for a Store entry: the value it set, or `None` inside if it
/// removed the entry. Without a change to that entry, this returns `None`.
pub(crate) fn written_entry(writes: &[StepWrite], entry: &str) -> Option<Option<Value>> {
    writes.iter().rev().find_map(|write| match write {
        StepWrite::SetEntry { key, value, .. } if key == entry => Some(Some(value.clone())),
        StepWrite::RemoveEntry { key } if key == entry => Some(None),
        _ => None,
    })
}

/// How many buffered Store mutations to `entry` exist in `writes`.
pub(crate) fn written_entry_count(writes: &[StepWrite], entry: &str) -> usize {
    writes
        .iter()
        .filter(|write| match write {
            StepWrite::SetEntry { key, .. } | StepWrite::RemoveEntry { key } => key == entry,
            StepWrite::Start { .. } | StepWrite::Cancel { .. } => false,
        })
        .count()
}

/// The Runs that `writes` start.
pub(crate) fn started(writes: &[StepWrite]) -> impl Iterator<Item = &Run> {
    writes.iter().filter_map(|write| match write {
        StepWrite::Start { run, .. } => Some(&**run),
        _ => None,
    })
}

/// Lists Store entries starting with `prefix` (ordered by key), overlaying any uncommitted
/// `SetEntry` and `RemoveEntry` writes buffered in the current Step.
pub(crate) fn list_store_entries_with_writes<S: JournalStore>(
    tx: &mut S,
    prefix: &str,
    writes: &[StepWrite],
) -> Result<Vec<(String, Value)>, S::Error> {
    let mut merged: BTreeMap<String, Value> = tx
        .store_entries(prefix)?
        .into_iter()
        .map(|entry| (entry.key, entry.value))
        .collect();
    for write in writes {
        match write {
            StepWrite::SetEntry { key, value, .. } if key.starts_with(prefix) => {
                merged.insert(key.clone(), value.clone());
            }
            StepWrite::RemoveEntry { key } if key.starts_with(prefix) => {
                merged.remove(key);
            }
            _ => {}
        }
    }
    Ok(merged.into_iter().collect())
}

/// Lists Runs matching `filter`, overlaying any uncommitted `Start` and `Cancel` writes buffered in
/// the current Step so reads inside the Step observe its own uncommitted writes.
pub(crate) fn list_runs_with_writes<S: JournalStore>(
    tx: &mut S,
    filter: &RunsFilter,
    writes: &[StepWrite],
    now: i64,
) -> Result<Vec<Run>, S::Error> {
    let has_run_writes = writes
        .iter()
        .any(|w| matches!(w, StepWrite::Start { .. } | StepWrite::Cancel { .. }));
    if !has_run_writes {
        return tx.list_runs(filter);
    }

    let mut overlay: BTreeMap<RunId, Run> = BTreeMap::new();
    // Simulate each workflow's concurrency FIFO queue read-only so buffered `Start` and `Cancel`
    // writes reflect `try_acquire_concurrency`'s exact `waiters_ahead == 0 && held < limit` rule.
    let mut concurrency_queues: BTreeMap<String, Vec<ConcurrencyPlace>> = BTreeMap::new();
    for write in writes {
        match write {
            StepWrite::Start { run, target } => {
                let mut virtual_run = (**run).clone();
                if let Some(limit) = target.concurrency {
                    let places = match concurrency_queues.get_mut(&virtual_run.workflow) {
                        Some(places) => places,
                        None => {
                            let loaded = tx.concurrency_places(&virtual_run.workflow)?;
                            concurrency_queues
                                .entry(virtual_run.workflow.clone())
                                .or_insert(loaded)
                        }
                    };
                    let held = places.iter().filter(|p| p.held).count();
                    let waiters = places.iter().filter(|p| !p.held).count();
                    let acquired = waiters == 0 && held < limit as usize;
                    if !acquired {
                        virtual_run.state = RunState::Waiting;
                    }
                    places.push(ConcurrencyPlace {
                        workflow: virtual_run.workflow.clone(),
                        run: virtual_run.id.clone(),
                        held: acquired,
                    });
                }
                overlay.insert(virtual_run.id.clone(), virtual_run);
            }
            StepWrite::Cancel { run: id, reason } => {
                let mut target_run = match overlay.get(id).cloned() {
                    Some(run) => run,
                    None => match tx.run(id)? {
                        Some(run) => run,
                        None => continue,
                    },
                };
                if !target_run.state.is_finished() {
                    let transition = transition_cancel_state(&mut target_run, reason.clone(), now);
                    if !matches!(transition, CancelTransition::TooLate(_)) {
                        let only_waiting = matches!(transition, CancelTransition::CleansUp);
                        let places = match concurrency_queues.get_mut(&target_run.workflow) {
                            Some(places) => places,
                            None => {
                                let loaded = tx.concurrency_places(&target_run.workflow)?;
                                concurrency_queues
                                    .entry(target_run.workflow.clone())
                                    .or_insert(loaded)
                            }
                        };
                        places.retain(|place| place.run != *id || (only_waiting && place.held));
                        overlay.insert(id.clone(), target_run);
                    }
                }
            }
            StepWrite::SetEntry { .. } | StepWrite::RemoveEntry { .. } => {}
        }
    }

    let mut cursor_in_tx = true;
    let cursor = match &filter.before {
        Some(before) => {
            let in_tx = tx.run(before)?;
            cursor_in_tx = in_tx.is_some();
            let run = overlay.get(before).cloned().or(in_tx);
            let Some(run) = run else {
                return Ok(Vec::new());
            };
            Some((run.effective_started_at(), run.id))
        }
        None => None,
    };

    let limit = filter.effective_limit();
    let mut results: Vec<Run> = overlay
        .values()
        .filter(|run| {
            filter.matches(run)
                && cursor
                    .as_ref()
                    .is_none_or(|cursor| run.is_after_cursor(cursor))
        })
        .cloned()
        .collect();

    let mut page_filter = filter.clone();
    if !cursor_in_tx {
        page_filter.before = None;
        page_filter.limit = Some(MAX_RUNS_LIMIT);
    } else {
        let fetch = u32::try_from(limit.saturating_add(overlay.len()))
            .unwrap_or(MAX_RUNS_LIMIT)
            .clamp(1, MAX_RUNS_LIMIT);
        page_filter.limit = Some(fetch);
    }

    let mut journal_kept = 0usize;
    loop {
        let batch = tx.list_runs(&page_filter)?;
        let batch_len = batch.len();
        let last_id = batch.last().map(|r| r.id.clone());
        for run in batch {
            if overlay.contains_key(&run.id) {
                continue;
            }
            if cursor
                .as_ref()
                .is_some_and(|cursor| !run.is_after_cursor(cursor))
            {
                continue;
            }
            results.push(run);
            journal_kept += 1;
            if journal_kept >= limit {
                break;
            }
        }
        if journal_kept >= limit || batch_len < page_filter.effective_limit() {
            break;
        }
        page_filter.before = last_id;
    }

    results.sort_by(cmp_runs_newest_first);
    results.truncate(limit);
    Ok(results)
}

/// Makes the changes, and returns the Runs that have to be driven because of them.
///
/// If another Run has taken or deleted the key of one to start, or modified a Store entry read by
/// `store.entry().update()`, this changes nothing and returns `None`.
pub(crate) fn apply<S: JournalStore>(
    tx: &mut S,
    writer: &RunId,
    writes: Vec<StepWrite>,
    now: i64,
) -> Result<Option<Vec<RunId>>, S::Error> {
    for write in &writes {
        match write {
            StepWrite::Start { run, .. } => {
                if let Some(key) = &run.key
                    && (tx.run_by_key(&run.workflow, key)?.is_some()
                        || tx.deleted_key_receipt(&run.workflow, key)?.is_some())
                {
                    return Ok(None);
                }
            }
            StepWrite::SetEntry {
                key,
                expected: Some(expected),
                ..
            } => {
                let exists = tx.store_entry(key)?.is_some();
                let revision = tx.store_revision(key)?;
                if exists != expected.exists || revision != expected.revision {
                    return Ok(None);
                }
            }
            _ => {}
        }
    }
    let mut ready = Vec::new();
    for write in writes {
        match write {
            StepWrite::SetEntry { key, value, .. } => {
                let revision = tx.store_revision(&key)? + 1;
                tx.put_store_entry(&StoreEntry {
                    key,
                    value,
                    revision,
                    writer: Some(writer.clone()),
                    updated_at: now,
                })?;
            }
            StepWrite::RemoveEntry { key } => tx.remove_store_entry(&key)?,
            StepWrite::Start { run, target } => {
                // Key absence and receipt absence were pre-checked before any mutation.
                let put = put_new_run(tx, *run, &target)?
                    .expect("pre-checked key has no deleted-key receipt");
                if put.wake {
                    ready.push(put.id);
                }
            }
            StepWrite::Cancel { run: id, reason } => {
                // It may have finished since the Step asked.
                if let Some(mut run) = tx.run(&id)?
                    && !run.state.is_finished()
                {
                    let cancelled = cancel_run(tx, &mut run, reason, now)?;
                    tx.put_run(&run)?;
                    match cancelled {
                        Cancel::CleansUp { wake } => {
                            if !ready.contains(&id) {
                                ready.push(id);
                            }
                            merge_wake(&mut ready, wake);
                        }
                        Cancel::Over { wake } => merge_wake(&mut ready, wake),
                        Cancel::TooLate(_) => {}
                    }
                }
            }
        }
    }
    Ok(Some(ready))
}
