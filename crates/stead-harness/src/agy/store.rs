//! What agy's databases say about its conversations.

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::{Connection, Row};

use super::events::anchor;
use super::transcript::io_error;
use crate::event::NativeSessionId;
use crate::reader::{ForkOrigin, ReaderError};
use crate::sqlite;
use crate::time::Timestamp;

/// A conversation's row in `conversation_summaries.db`, which agy's own picker reads.
pub(super) struct Summary {
    pub title: String,
    /// The workspace folders as a JSON list of `file:` URIs.
    pub workspace_uris: String,
    /// The conversation that started this one as a Subagent, or an empty string.
    pub parent: String,
    pub last_modified: Option<Timestamp>,
    /// Whether agy was working on it when it last updated the row. This stays set when agy is
    /// killed.
    pub running: bool,
}

/// Reads the row of every conversation in the index, or only of `conversation`. A home without
/// an index has none.
pub(super) fn summaries(
    index: &Path,
    conversation: Option<&NativeSessionId>,
) -> Result<BTreeMap<String, Summary>, ReaderError> {
    let read = |database: &Connection| -> rusqlite::Result<_> {
        let mut statement = database.prepare(
            "SELECT conversation_id, title, workspace_uris, parent_conversation_id, \
                    last_modified_time, \
                    status = 'CASCADE_RUN_STATUS_RUNNING' OR not_fully_idle \
             FROM conversation_summaries \
             WHERE ?1 IS NULL OR conversation_id = ?1",
        )?;
        let rows = statement.query_map([conversation.map(NativeSessionId::as_str)], summary)?;
        rows.collect()
    };
    if !index.exists() {
        return Ok(BTreeMap::new());
    }
    let database = sqlite::open_read_only(index).map_err(|source| io_error(index, source))?;
    read(&database).map_err(|err| io_error(index, std::io::Error::other(err)))
}

fn summary(row: &Row<'_>) -> rusqlite::Result<(String, Summary)> {
    let last_modified: String = row.get(4)?;
    let summary = Summary {
        title: row.get(1)?,
        workspace_uris: row.get(2)?,
        parent: row.get(3)?,
        // Year 1 stands for never.
        last_modified: Timestamp::from_rfc3339(&last_modified).filter(|time| time.0 > 0),
        running: row.get(5)?,
    };
    Ok((row.get(0)?, summary))
}

/// Reads where a conversation was forked from out of its own database.
///
/// A database that can't be read counts as recording no fork, because the conversation itself
/// is still in its transcript.
pub(super) fn fork_origin(database: &Path) -> Option<ForkOrigin> {
    if !database.exists() {
        return None;
    }
    let database = sqlite::open_read_only(database).ok()?;
    let mut statement = database
        .prepare("SELECT data FROM parent_references ORDER BY idx DESC")
        .ok()?;
    let references = statement.query_map([], |row| row.get(0)).ok()?;
    // A Fork of a Fork can keep its parent's references before its own.
    references
        .filter_map(|data: rusqlite::Result<Vec<u8>>| fork_reference(&data.ok()?))
        .next()
}

/// Reads a fork from a `CortexTrajectoryReference`, the only protobuf message this reader
/// decodes. The field numbers come from the descriptors in agy 1.6.1. The message has other
/// uses, such as the steps a compaction pruned.
fn fork_reference(mut message: &[u8]) -> Option<ForkOrigin> {
    const STEP_INDEX: u64 = 2;
    const REFERENCE_TYPE: u64 = 5;
    const CONVERSATION_ID: u64 = 6;
    /// `REFERENCE_TYPE_FORK` and `REFERENCE_TYPE_SUBAGENT_FORK`.
    const FORKS: [u64; 2] = [2, 6];

    let (mut step, mut reference_type, mut conversation) = (0, 0, None);
    while !message.is_empty() {
        let tag = varint(&mut message)?;
        match tag & 7 {
            0 => {
                let value = varint(&mut message)?;
                match tag >> 3 {
                    STEP_INDEX => step = value,
                    REFERENCE_TYPE => reference_type = value,
                    _ => {}
                }
            }
            2 => {
                let len = usize::try_from(varint(&mut message)?).ok()?;
                let value = message.split_off(..len)?;
                if tag >> 3 == CONVERSATION_ID {
                    conversation = Some(std::str::from_utf8(value).ok()?);
                }
            }
            _ => return None,
        }
    }
    let conversation = conversation.filter(|id| !id.is_empty())?;
    FORKS.contains(&reference_type).then(|| ForkOrigin {
        session_id: NativeSessionId::new(conversation),
        at: Some(anchor(step)),
    })
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let byte = *bytes.split_off_first()?;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}
