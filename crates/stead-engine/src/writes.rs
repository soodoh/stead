//! What a Step changes outside its Run. The changes are kept until the Step ends, and commit in the
//! same transaction as its result. One that `onEnd` makes outside a Step commits at once.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::controls::{Cancel, NewestWorkflow, cancel_run, put_new_run};
use crate::journal::{JournalStore, StoreEntry};
use crate::queues::merge_wake;
use crate::run::{MAX_RUNS_LIMIT, Run, RunEnd, RunId, RunOutcome, RunState, RunsFilter};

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
    let mut pending_concurrency: BTreeMap<String, usize> = BTreeMap::new();
    for write in writes {
        match write {
            StepWrite::Start { run, target } => {
                let mut virtual_run = (**run).clone();
                if let Some(limit) = target.concurrency {
                    let existing_held = tx
                        .concurrency_places(&virtual_run.workflow)?
                        .iter()
                        .filter(|p| p.held)
                        .count();
                    let extra = pending_concurrency
                        .entry(virtual_run.workflow.clone())
                        .or_default();
                    if existing_held + *extra < limit as usize {
                        *extra += 1;
                    } else {
                        virtual_run.state = RunState::Waiting;
                    }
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
                    apply_virtual_cancel(&mut target_run, reason.clone(), now);
                    overlay.insert(id.clone(), target_run);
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
                && cursor.as_ref().is_none_or(|(ts, id)| {
                    (run.effective_started_at(), run.id.as_str()) < (*ts, id.as_str())
                })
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
            if cursor.as_ref().is_some_and(|(ts, id)| {
                (run.effective_started_at(), run.id.as_str()) >= (*ts, id.as_str())
            }) {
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

    results.sort_by(|a, b| {
        (b.effective_started_at(), b.id.as_str()).cmp(&(a.effective_started_at(), a.id.as_str()))
    });
    results.truncate(limit);
    Ok(results)
}

fn apply_virtual_cancel(run: &mut Run, reason: String, now: i64) {
    let on_end_began = run.end.as_ref().filter(|_| !run.stop_agents);
    if on_end_began.is_some() && !matches!(run.state, RunState::Paused | RunState::Held) {
        return;
    }
    let over = on_end_began.is_some();
    run.end = Some(RunEnd {
        outcome: RunOutcome::Cancelled,
        reason: Some(reason),
    });
    run.resumes = 0;
    run.error = None;
    if over {
        run.state = RunState::Cancelled;
        run.finished_at = Some(now);
        run.upgrade_to = None;
    } else {
        run.state = RunState::Running;
        run.stop_agents = true;
    }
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
                let Ok(put) = put_new_run(tx, *run, &target)? else {
                    return Ok(None);
                };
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
