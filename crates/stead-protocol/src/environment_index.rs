//! The Environment index: the records of everything an Environment holds that every client
//! keeps in sync, such as its Threads, its Projects and its settings.
//!
//! The index is one set of [`IndexRecord`]s, each named by its kind and its key. An
//! [`IndexChange`] upserts or deletes one, and one seq, shared by every kind, orders all
//! changes. This module knows nothing about any kind: each feature spec defines its own
//! kinds, what their keys are, and the JSON their values hold, so a client carries a kind it
//! doesn't know like any other.
//!
//! [`stream`](crate::stream) says how a client subscribes to the index.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

use crate::codec::MAX_FRAME_LEN;

/// How long a change to the index can be resumed from: 7 days. A client that missed a change
/// at least this old gets a snapshot.
pub const INDEX_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The most bytes a record may take as JSON. The 1 KiB below [`MAX_FRAME_LEN`] is more than the
/// frame around it takes up. A record is never cut short, because only its kind knows its shape,
/// so whoever writes the kind keeps it within this.
pub const MAX_RECORD_LEN: usize = MAX_FRAME_LEN - 1024;

/// One record of the Environment index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct IndexRecord {
    /// What sort of record it is. The feature that defines the kind names it, in snake_case.
    pub kind: String,
    /// Which record of its kind it is, unique within the kind.
    pub key: String,
    /// What the record says, shaped by its kind.
    pub value: Value,
}

/// A change to one record of the Environment index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IndexChange {
    /// Adds the record, or replaces the whole record with the same kind and key.
    Upsert {
        /// The record as it now is.
        record: IndexRecord,
    },
    /// Removes the record, if there is one.
    Delete {
        /// The record's kind.
        kind: String,
        /// The record's key.
        key: String,
    },
}

/// The records the Environment index holds at one point, at most one for each kind and key.
///
/// It serializes as a JSON array of [`IndexRecord`]s, ordered by kind and then key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IndexRecords(BTreeMap<String, BTreeMap<String, Value>>);

impl IndexRecords {
    /// No records.
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies one change.
    pub fn apply(&mut self, change: IndexChange) {
        match change {
            IndexChange::Upsert { record } => self.upsert(record),
            IndexChange::Delete { kind, key } => {
                if let Some(of_kind) = self.0.get_mut(&kind) {
                    of_kind.remove(&key);
                    if of_kind.is_empty() {
                        self.0.remove(&kind);
                    }
                }
            }
        }
    }

    /// The value of the record with this kind and key.
    pub fn get(&self, kind: &str, key: &str) -> Option<&Value> {
        self.0.get(kind)?.get(key)
    }

    /// The key and value of every record of `kind`, in key order.
    pub fn of_kind(&self, kind: &str) -> impl Iterator<Item = (&str, &Value)> {
        let of_kind = self.0.get(kind).into_iter().flatten();
        of_kind.map(|(key, value)| (key.as_str(), value))
    }

    /// Whether there are no records.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn upsert(&mut self, record: IndexRecord) {
        let of_kind = self.0.entry(record.kind).or_default();
        of_kind.insert(record.key, record.value);
    }
}

impl FromIterator<IndexRecord> for IndexRecords {
    /// The last record wins where several share a kind and key.
    fn from_iter<I: IntoIterator<Item = IndexRecord>>(iter: I) -> Self {
        let mut records = Self::new();
        for record in iter {
            records.upsert(record);
        }
        records
    }
}

impl IntoIterator for IndexRecords {
    type Item = IndexRecord;
    type IntoIter = std::vec::IntoIter<IndexRecord>;

    /// The records, ordered by kind and then key.
    fn into_iter(self) -> Self::IntoIter {
        let records: Vec<IndexRecord> = self
            .0
            .into_iter()
            .flat_map(|(kind, of_kind)| {
                of_kind.into_iter().map(move |(key, value)| IndexRecord {
                    kind: kind.clone(),
                    key,
                    value,
                })
            })
            .collect();
        records.into_iter()
    }
}

impl Serialize for IndexRecords {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.clone())
    }
}
