//! What a rollout holds: one record per line, the first of which describes the session. A
//! session forked or reverted by a recent Codex continues another rollout, up to an ordinal,
//! rather than copying it.

use std::collections::BTreeSet;
use std::io::BufRead;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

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
    /// The place of the first record of the session's oldest rollout that is still read.
    pub(super) started_at: String,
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
    /// Whether the session was reverted, which dropped Turns from it.
    pub(super) reverted: bool,
    /// The fork point of an attached fork, whose records don't include it.
    pub(super) hidden_fork_point: Option<Anchor>,
}

/// The last item that `records` show before the ordinal `end`, which is where a fork that
/// kept them up to there was made.
pub(super) fn fork_point(records: &[Record], end: u64) -> Option<Anchor> {
    let kept = records
        .iter()
        .take_while(|record| record.ordinal < end)
        .count();
    events::map(&records[..kept]).events.pop()?.event.anchor
}

/// Reads what the first record of the rollout in `file` says.
pub(super) fn meta(file: &RolloutFile) -> Result<Meta, ReaderError> {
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
    /// Reads a session's own conversation from its current rollout and what that continues.
    pub(super) fn load(&self, file: &RolloutFile) -> Result<Rollout, ReaderError> {
        let (meta, mut records) = self.history(file)?;
        let hidden_fork_point = meta
            .fork_end
            .filter(|_| meta.attached)
            .and_then(|end| fork_point(&records, end));
        records.retain(|record| record.ordinal >= meta.own_from());
        if meta.attached {
            // A fork made in the middle of a Turn first says that the Turn, which it doesn't
            // show, was aborted.
            let boundary = records
                .iter()
                .position(|record| events::turn_boundary(&record.payload).is_some());
            if let Some(at) = boundary
                && records[at].payload["type"] == "turn_aborted"
            {
                records.remove(at);
            }
        }
        let reverted = file.rollout_id != file.session_id;
        Ok(Rollout {
            meta,
            records,
            reverted,
            hidden_fork_point,
        })
    }

    /// Reads a rollout, preceded by as much of the rollouts it continues as it continues.
    pub(super) fn history(&self, file: &RolloutFile) -> Result<(Meta, Vec<Record>), ReaderError> {
        let (mut meta, mut records) = read_file(file)?;
        if meta.parent.is_some() && !meta.numbered {
            self.drop_copied_history(&meta, &mut records);
        }
        let mut seen = BTreeSet::from([file.rollout_id.clone()]);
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
            if earlier.id == meta.id {
                meta.started_at = earlier.started_at;
                // A revert of an older fork may not say where the fork was made. A rollout
                // from before it does.
                meta.fork_end = meta.fork_end.or(earlier.fork_end);
            }
            inherited.retain(|record| record.ordinal < end);
            inherited.append(&mut records);
            records = inherited;
            base = earlier.base;
        }
        Ok((meta, records))
    }

    /// Drops what an older Codex copied into a Subagent's rollout from its parent's, as context
    /// for the model: everything before the first Turn that isn't one of the parent's.
    fn drop_copied_history(&self, meta: &Meta, records: &mut Vec<Record>) {
        // Archiving the parent moves its rollout, and leaves the Subagent's where it is.
        let parent = meta
            .parent
            .as_ref()
            .and_then(|id| self.sessions.get(id).or_else(|| self.rollouts.get(id)));
        let Some(Ok((_, parent))) = parent.map(read_file) else {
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
        timestamp: line.timestamp.as_deref().and_then(timestamp),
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
        started_at: first.place(),
        numbered,
        cwd: text("cwd").filter(|cwd| !cwd.is_empty()).map(PathBuf::from),
        created_at: meta["timestamp"].as_str().and_then(timestamp),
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

fn timestamp(text: &str) -> Option<Timestamp> {
    let at = OffsetDateTime::parse(text, &Rfc3339).ok()?;
    let millis = at.unix_timestamp_nanos() / 1_000_000;
    i64::try_from(millis).ok().map(Timestamp::from_unix_millis)
}
