//! What a rollout holds: one record per line, the first of which describes the session. A
//! session forked or reverted by a recent Codex continues another rollout, up to an ordinal,
//! rather than copying it.

use std::collections::BTreeSet;
use std::io::BufRead;
use std::ops::Range;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use super::store::{self, Index, RolloutFile};
use super::{events, read_error};
use crate::event::Anchor;
use crate::reader::{FlagReason, ReaderError};
use crate::time::Timestamp;

/// One line of a rollout.
#[derive(Debug)]
pub(super) struct Record {
    /// The record's ordinal, or its line number where Codex numbers no records.
    pub(super) ordinal: u64,
    /// The id of the record's rollout, if a revert started that rollout.
    reverted_in: Option<String>,
    /// Whether it comes from a Subagent's rollout, which a fork of the Subagent goes on with, or
    /// from an older fork of one, whose own records can't be told from those it copied.
    pub(super) of_subagent: bool,
    pub(super) timestamp: Option<Timestamp>,
    pub(super) kind: String,
    pub(super) payload: Value,
}

impl Record {
    /// What names the record among all that its session ever held: its ordinal. A revert
    /// numbers its rollout from the cut, reusing the ordinals of what it discarded, so that
    /// rollout's id comes before them.
    pub(super) fn place(&self) -> String {
        match &self.reverted_in {
            Some(rollout) => format!("{rollout}:{}", self.ordinal),
            None => self.ordinal.to_string(),
        }
    }
}

/// What the first record says about the session.
#[derive(Debug)]
pub(super) struct Meta {
    pub(super) id: String,
    /// The place of the first record. [`Index`] takes this, `created_at` and a missing
    /// `fork_end` from the session's first rollout, where a revert started this one.
    pub(super) first_place: String,
    /// Whether Codex numbers the records.
    numbered: bool,
    pub(super) cwd: Option<PathBuf>,
    pub(super) created_at: Option<Timestamp>,
    /// The session that started this one as a Subagent.
    pub(super) parent: Option<String>,
    pub(super) agent_name: Option<String>,
    pub(super) agent_role: Option<String>,
    /// The session this one was forked from.
    pub(super) forked_from: Option<String>,
    /// The first ordinal of that session that the fork didn't keep.
    pub(super) fork_end: Option<u64>,
    /// Whether this is a fork attached to that session, such as a side chat, which shows only
    /// its own conversation.
    attached: bool,
    /// The rollout this one continues, and the first ordinal of it that it doesn't.
    base: Option<(String, u64)>,
    /// Where a Subagent's own conversation starts. It can carry its parent's records as
    /// context for the model, which are not part of it.
    subagent_start: Option<u64>,
}

impl Meta {
    /// The first ordinal of the session's own conversation.
    pub(super) fn own_from(&self) -> u64 {
        self.subagent_start
            .or_else(|| self.fork_end.filter(|_| self.attached))
            .unwrap_or_default()
    }
}

/// A session's records, what it continues included.
pub(super) struct Rollout {
    pub(super) meta: Meta,
    pub(super) records: Vec<Record>,
    /// Subagents explicitly spawned in the discarded tail of rollouts this one continued from.
    pub(super) dropped_spawns: BTreeSet<String>,
    /// The fork point of an attached fork, whose records don't include it.
    pub(super) hidden_fork_point: Option<Anchor>,
}

impl Rollout {
    /// Whether what the session did at `time` was reverted since, or dropped by a rollback of
    /// the record ranges in `rolled_back`.
    pub(super) fn discarded(&self, time: Timestamp, rolled_back: &[Range<usize>]) -> bool {
        let reverted = self.records.iter().enumerate().any(|(at, record)| {
            // A revert goes on in a rollout of its own after the last record it kept.
            if record.kind != "session_meta" || record.reverted_in.is_none() {
                return false;
            }
            let Some(start) = record.timestamp else {
                return false;
            };
            if time >= start {
                return false;
            }
            if at == 0 {
                true
            } else {
                self.records[..at]
                    .iter()
                    .filter_map(|kept| kept.timestamp)
                    .max()
                    .is_some_and(|kept| kept < time)
            }
        });
        reverted
            || rolled_back.iter().any(|dropped| {
                let start = self.records[dropped.clone()]
                    .iter()
                    .filter_map(|record| record.timestamp)
                    .min();
                let end = self
                    .records
                    .get(dropped.end)
                    .and_then(|record| record.timestamp);
                match (start, end) {
                    (Some(start), Some(end)) => start <= time && time < end,
                    (Some(start), None) => {
                        let max = self.records[dropped.clone()]
                            .iter()
                            .filter_map(|record| record.timestamp)
                            .max();
                        start <= time && max.is_some_and(|max| time <= max)
                    }
                    _ => false,
                }
            })
    }

    /// When the last record was written that a fork kept of the session it was forked from.
    pub(super) fn inherited_until(&self) -> Option<Timestamp> {
        let end = self.meta.fork_end?;
        inherited_prefix(&self.records, &self.meta.id, end)
            .iter()
            .filter_map(|record| record.timestamp)
            .max()
    }
}

/// The inherited records of `session_id` before ordinal `end`, stopping at the session's own
/// metadata so a revert into the parent's ordinals never counts as inherited.
fn inherited_prefix<'a>(records: &'a [Record], session_id: &str, end: u64) -> &'a [Record] {
    let kept = records
        .iter()
        .take_while(|record| {
            record.ordinal < end
                && !(record.kind == "session_meta" && record.payload["id"] == session_id)
        })
        .count();
    &records[..kept]
}

/// The last item that `records` show before the ordinal `end`, which is where a fork that
/// kept them up to there was made.
pub(super) fn fork_point(records: &[Record], session_id: &str, end: u64) -> Option<Anchor> {
    let kept = inherited_prefix(records, session_id, end);
    events::map(kept).events.pop()?.event.anchor
}

/// Reads what the first record of the rollout in `file` says.
pub(super) fn first_record_meta(file: &RolloutFile) -> Result<Meta, ReaderError> {
    let path = &file.path;
    let mut lines = store::open(path).map_err(|err| read_error(path, err))?;
    let mut line = Vec::new();
    lines
        .read_until(b'\n', &mut line)
        .map_err(|err| read_error(path, err))?;
    record(&line, 0)
        .and_then(|(mut first, numbered)| {
            first.reverted_in = reverted_rollout(file);
            describe(&first, numbered, file)
        })
        .ok_or_else(no_metadata)
}

fn no_metadata() -> ReaderError {
    ReaderError::Flagged(FlagReason::Undecodable {
        detail: "it doesn't start with session metadata".to_owned(),
    })
}

impl Index {
    /// Reads what the first records of a session's current rollout and of its first one say.
    pub(super) fn meta(&self, file: &RolloutFile) -> Result<Meta, ReaderError> {
        let mut meta = first_record_meta(file)?;
        self.complete(&mut meta, file);
        Ok(meta)
    }

    /// Adds to the `meta` of the rollout in `file` what only the session's first rollout says.
    /// A revert to before the session's own first Turn doesn't continue that rollout.
    fn complete(&self, meta: &mut Meta, file: &RolloutFile) {
        if file.rollout_id == meta.id {
            return;
        }
        let first = self.rollouts.get(&meta.id);
        let Some(Ok(first)) = first.map(first_record_meta) else {
            return;
        };
        meta.first_place = first.first_place;
        // A revert dates its rollout from when it was made.
        meta.created_at = first.created_at.or(meta.created_at);
        // It may not say where an older fork was made.
        meta.fork_end = meta.fork_end.or(first.fork_end);
    }

    /// Reads a session's own conversation from its current rollout and what that continues.
    pub(super) fn load(&self, file: &RolloutFile) -> Result<Rollout, ReaderError> {
        let (meta, mut records, dropped_spawns) = self.history(file)?;
        let hidden_fork_point = meta
            .fork_end
            .filter(|_| meta.attached)
            .and_then(|end| fork_point(&records, &meta.id, end));
        records.retain(|record| record.ordinal >= meta.own_from());
        Ok(Rollout {
            meta,
            records,
            dropped_spawns,
            hidden_fork_point,
        })
    }

    /// Reads a rollout, preceded by as much of the rollouts it continues as it continues, along
    /// with any Subagents explicitly named in the discarded tails of those earlier rollouts.
    pub(super) fn history(
        &self,
        file: &RolloutFile,
    ) -> Result<(Meta, Vec<Record>, BTreeSet<String>), ReaderError> {
        let (mut meta, mut records) = read_file(file)?;
        self.complete(&mut meta, file);
        if !meta.numbered
            && let Some(parent) = self.copied_parent(&meta)
        {
            self.drop_copied_history(&parent, &mut records);
            // An older fork of a Subagent copies its records, which are not marked.
            for record in &mut records {
                record.of_subagent = true;
            }
        }
        // What the sessions it continues don't show of theirs, it doesn't either.
        let mut shown_from = 0;
        let mut seen = BTreeSet::from([file.rollout_id.clone()]);
        let mut dropped_spawns = BTreeSet::new();
        let mut base = meta.base.clone();
        while let Some((rollout_id, end)) = base {
            let gone = || {
                ReaderError::Flagged(FlagReason::Undecodable {
                    detail: format!("its history continues rollout {rollout_id}, which is gone"),
                })
            };
            if !seen.insert(rollout_id.clone()) {
                return Err(gone());
            }
            let file = self.rollouts.get(&rollout_id).ok_or_else(gone)?;
            let (earlier, mut inherited) = read_file(file)?;
            if earlier.id != meta.id {
                shown_from = shown_from.max(earlier.own_from());
            }
            for record in inherited.iter().filter(|record| record.ordinal >= end) {
                events::collect_spawned_ids(record, &mut dropped_spawns);
            }
            inherited.retain(|record| (shown_from..end).contains(&record.ordinal));
            inherited.append(&mut records);
            records = inherited;
            base = earlier.base;
        }
        Ok((meta, records, dropped_spawns))
    }

    /// The parent whose history an older rollout can start with: that of the Subagent it is,
    /// or of the one it was forked from.
    fn copied_parent(&self, meta: &Meta) -> Option<String> {
        let mut parent = meta.parent.clone();
        let mut origin = meta.forked_from.clone();
        let mut seen = BTreeSet::new();
        while parent.is_none() {
            let id = origin.filter(|id| !seen.contains(id))?;
            let from = first_record_meta(self.file(&id)?).ok()?;
            seen.insert(id);
            parent = from.parent;
            origin = from.forked_from;
        }
        parent
    }

    /// Drops what an older Codex copied into a Subagent's rollout from that of its `parent`, as
    /// context for the model, and from there into an older fork of the Subagent: everything
    /// before the first Turn that isn't one of the parent's.
    fn drop_copied_history(&self, parent: &str, records: &mut Vec<Record>) {
        // Archiving the parent moves its rollout, and leaves the Subagent's where it is.
        let Some(Ok((_, parent))) = self.file(parent).map(read_file) else {
            return;
        };
        let parents: BTreeSet<&str> = parent.iter().filter_map(started_turn).collect();
        if !records
            .iter()
            .filter_map(started_turn)
            .any(|turn| parents.contains(turn))
        {
            return;
        }
        let own = records
            .iter()
            .position(|record| started_turn(record).is_some_and(|turn| !parents.contains(turn)));
        records.drain(..own.unwrap_or(records.len()));
    }
}

/// Reads every record of one file. Lines that aren't records are skipped, as Codex does,
/// among them a last line that is still being written.
fn read_file(file: &RolloutFile) -> Result<(Meta, Vec<Record>), ReaderError> {
    let path: &Path = &file.path;
    let reverted_in = reverted_rollout(file);
    let mut lines = store::open(path).map_err(|err| read_error(path, err))?;
    let mut records = Vec::new();
    let mut numbered = false;
    let mut line = Vec::new();
    for number in 0.. {
        line.clear();
        let read = lines
            .read_until(b'\n', &mut line)
            .map_err(|err| read_error(path, err))?;
        if read == 0 {
            break;
        }
        if let Some((mut record, has_ordinal)) = record(&line, number) {
            record.reverted_in.clone_from(&reverted_in);
            numbered |= has_ordinal && records.is_empty();
            records.push(record);
        }
    }
    let meta = records
        .first()
        .and_then(|first| describe(first, numbered, file))
        .ok_or_else(no_metadata)?;
    for record in &mut records {
        record.of_subagent = meta.parent.is_some();
    }
    Ok((meta, records))
}

/// The id of the Turn that `record` starts, if it starts one.
fn started_turn(record: &Record) -> Option<&str> {
    let event = &record.payload;
    let starts = matches!(
        events::turn_boundary(event),
        Some(events::TurnBoundary::Start)
    );
    event["turn_id"].as_str().filter(|_| starts)
}

/// The id of the rollout in `file`, if a revert started it.
fn reverted_rollout(file: &RolloutFile) -> Option<String> {
    (file.rollout_id != file.session_id).then(|| file.rollout_id.clone())
}

/// Reads one line, and whether Codex numbered it.
fn record(line: &[u8], number: u64) -> Option<(Record, bool)> {
    #[derive(Deserialize)]
    struct Line {
        timestamp: Option<String>,
        ordinal: Option<u64>,
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        payload: Value,
    }

    let line: Line = serde_json::from_slice(line).ok()?;
    let numbered = line.ordinal.is_some();
    let record = Record {
        ordinal: line.ordinal.unwrap_or(number),
        reverted_in: None,
        of_subagent: false,
        timestamp: line.timestamp.as_deref().and_then(Timestamp::from_rfc3339),
        kind: line.kind,
        payload: line.payload,
    };
    Some((record, numbered))
}

fn describe(first: &Record, numbered: bool, file: &RolloutFile) -> Option<Meta> {
    if first.kind != "session_meta" {
        return None;
    }
    let meta = &first.payload;
    let text = |key: &str| meta[key].as_str().map(str::to_owned);
    let spawn = &meta["source"]["subagent"]["thread_spawn"];
    let base = &meta["history_base"];
    let base = base["thread_id"]
        .as_str()
        .map(str::to_owned)
        .zip(base["end_ordinal_exclusive"].as_u64());
    let id = text("id")?;
    let forked_from = text("forked_from_id");
    // Codex's rule for a fork that records no cutoff: its history base is where it was made
    // only in the session's first rollout, or where the base names the parent. A revert's
    // base can otherwise be anywhere in the fork's own conversation.
    let fork_end = forked_from.as_ref().and_then(|from| {
        meta["forked_from_ordinal_exclusive"].as_u64().or_else(|| {
            base.as_ref()
                .filter(|(rollout, _)| rollout == from || file.rollout_id == id)
                .map(|(_, end)| *end)
        })
    });
    Some(Meta {
        id,
        first_place: first.place(),
        numbered,
        cwd: text("cwd").filter(|cwd| !cwd.is_empty()).map(PathBuf::from),
        created_at: meta["timestamp"].as_str().and_then(Timestamp::from_rfc3339),
        parent: text("parent_thread_id")
            .or_else(|| spawn["parent_thread_id"].as_str().map(str::to_owned)),
        agent_name: text("agent_nickname").or_else(|| text("agent_path")),
        agent_role: text("agent_role"),
        forked_from,
        fork_end,
        attached: meta["attached_thread"] == true,
        base,
        subagent_start: meta["subagent_history_start_ordinal"].as_u64(),
    })
}
