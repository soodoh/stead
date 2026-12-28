//! What a Step changes outside its Run. The changes are kept until the Step ends, and commit in the
//! same transaction as its result. One that `onEnd` makes outside a Step commits at once.

use serde_json::Value;

use crate::controls::{Cancel, cancel_run, merge_wake, put_new_run};
use crate::journal::{JournalStore, StoreEntry, VersionSource};
use crate::run::{Run, RunId};

/// One change.
#[derive(Clone)]
pub(crate) enum StepWrite {
    SetEntry {
        key: String,
        value: Value,
    },
    RemoveEntry {
        key: String,
    },
    /// Starts a Run whose key was free when the Step asked for it.
    Start {
        run: Box<Run>,
        source: Box<VersionSource>,
        concurrency: Option<u32>,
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
        StepWrite::SetEntry { key, value } if key == entry => Some(Some(value.clone())),
        StepWrite::RemoveEntry { key } if key == entry => Some(None),
        _ => None,
    })
}

/// The Runs that `writes` start.
pub(crate) fn started(writes: &[StepWrite]) -> impl Iterator<Item = &Run> {
    writes.iter().filter_map(|write| match write {
        StepWrite::Start { run, .. } => Some(&**run),
        _ => None,
    })
}

/// Makes the changes, and returns the Runs that have to be driven because of them.
///
/// If another Run has taken the key of one to start, this changes nothing and returns `None`. The
/// Step was told the wrong id then.
pub(crate) fn apply<S: JournalStore>(
    tx: &mut S,
    writer: &RunId,
    writes: Vec<StepWrite>,
    now: i64,
) -> Result<Option<Vec<RunId>>, S::Error> {
    for run in started(&writes) {
        if let Some(key) = &run.key
            && tx.run_by_key(&run.workflow, key)?.is_some()
        {
            return Ok(None);
        }
    }
    let mut ready = Vec::new();
    for write in writes {
        match write {
            StepWrite::SetEntry { key, value } => {
                let revision = tx.store_entry(&key)?.map_or(0, |entry| entry.revision) + 1;
                tx.put_store_entry(&StoreEntry {
                    key,
                    value,
                    revision,
                    writer: Some(writer.clone()),
                    updated_at: now,
                })?;
            }
            StepWrite::RemoveEntry { key } => tx.remove_store_entry(&key)?,
            StepWrite::Start {
                run,
                source,
                concurrency,
            } => {
                let put = put_new_run(tx, *run, &source, concurrency)?;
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
