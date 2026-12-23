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

use super::read_error;
use super::store::{self, Index, RolloutFile};
use crate::reader::{FlagReason, ReaderError};
use crate::time::Timestamp;

/// One line of a rollout.
#[derive(Debug)]
pub(super) struct Record {
    /// The record's ordinal, or its line number where Codex numbers no records.
    pub(super) ordinal: u64,
    pub(super) timestamp: Option<Timestamp>,
    pub(super) kind: String,
    pub(super) payload: Value,
}

/// What the first record says about the session.
#[derive(Debug)]
pub(super) struct Meta {
    pub(super) id: String,
    /// The first record's ordinal.
    pub(super) ordinal: u64,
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
    /// The rollout this one continues, and the first ordinal of it that it doesn't.
    base: Option<(String, u64)>,
    /// The first ordinal of the session's own conversation. A Subagent can carry its
    /// parent's records as context for the model, which are not part of it.
    own_from: u64,
}

/// A session's records, what it continues included.
pub(super) struct Rollout {
    pub(super) meta: Meta,
    pub(super) records: Vec<Record>,
}

/// Reads what the first record of the rollout at `path` says.
pub(super) fn meta(path: &Path) -> Result<Meta, ReaderError> {
    let mut lines = store::open(path).map_err(|err| read_error(path, err))?;
    let mut line = Vec::new();
    lines
        .read_until(b'\n', &mut line)
        .map_err(|err| read_error(path, err))?;
    record(&line, 0)
        .and_then(|first| describe(&first))
        .ok_or_else(no_metadata)
}

fn no_metadata() -> ReaderError {
    ReaderError::Flagged(FlagReason::Undecodable {
        detail: "it doesn't start with session metadata".to_owned(),
    })
}

impl Index {
    /// Reads a rollout, preceded by as much of the rollouts it continues as it continues.
    pub(super) fn load(&self, file: &RolloutFile) -> Result<Rollout, ReaderError> {
        let (meta, mut records) = read_file(&file.path)?;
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
            let (earlier, mut inherited) = read_file(&file.path)?;
            inherited.retain(|record| record.ordinal < end);
            inherited.append(&mut records);
            records = inherited;
            base = earlier.base;
        }
        records.retain(|record| record.ordinal >= meta.own_from);
        Ok(Rollout { meta, records })
    }
}

/// Reads every record of one file. Lines that aren't records are skipped, as Codex does,
/// among them a last line that is still being written.
fn read_file(path: &Path) -> Result<(Meta, Vec<Record>), ReaderError> {
    let mut lines = store::open(path).map_err(|err| read_error(path, err))?;
    let mut records = Vec::new();
    let mut line = Vec::new();
    for number in 0.. {
        line.clear();
        let read = lines
            .read_until(b'\n', &mut line)
            .map_err(|err| read_error(path, err))?;
        if read == 0 {
            break;
        }
        records.extend(record(&line, number));
    }
    let meta = records.first().and_then(describe).ok_or_else(no_metadata)?;
    Ok((meta, records))
}

fn record(line: &[u8], number: u64) -> Option<Record> {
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
    Some(Record {
        ordinal: line.ordinal.unwrap_or(number),
        timestamp: line.timestamp.as_deref().and_then(timestamp),
        kind: line.kind,
        payload: line.payload,
    })
}

fn describe(first: &Record) -> Option<Meta> {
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
    let fork_end = meta["forked_from_ordinal_exclusive"]
        .as_u64()
        .or_else(|| base.as_ref().map(|(_, end)| *end));
    // A forked Subagent's session shows only what came after the fork.
    let attached = meta["attached_thread"] == true;
    let own_from = meta["subagent_history_start_ordinal"]
        .as_u64()
        .or_else(|| fork_end.filter(|_| attached))
        .unwrap_or_default();
    Some(Meta {
        id: text("id")?,
        ordinal: first.ordinal,
        cwd: text("cwd").filter(|cwd| !cwd.is_empty()).map(PathBuf::from),
        created_at: meta["timestamp"].as_str().and_then(timestamp),
        parent: text("parent_thread_id")
            .or_else(|| spawn["parent_thread_id"].as_str().map(str::to_owned)),
        agent_name: text("agent_nickname").or_else(|| text("agent_path")),
        agent_role: text("agent_role"),
        forked_from: text("forked_from_id"),
        fork_end,
        base,
        own_from,
    })
}

fn timestamp(text: &str) -> Option<Timestamp> {
    let at = OffsetDateTime::parse(text, &Rfc3339).ok()?;
    let millis = at.unix_timestamp_nanos() / 1_000_000;
    i64::try_from(millis).ok().map(Timestamp::from_unix_millis)
}
