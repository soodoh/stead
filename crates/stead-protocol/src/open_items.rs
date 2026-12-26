//! A Project's Open items: its open Threads, its open non-ephemeral Terminals, and each open
//! Thread's Tab and Pane [`ThreadLayout`], published to the Environment index under
//! [`OPEN_ITEMS_RECORD_KIND`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::layout::ThreadLayout;
use crate::project::ProjectId;
use crate::terminal::TerminalId;
use crate::thread_log::ThreadId;

/// The [kind](crate::environment_index::IndexRecord::kind) of an Open items record in the
/// Environment index. Its [key](crate::environment_index::IndexRecord::key) is the Project's
/// [`ProjectId`], and its value has the shape of [`OpenItemsRecord`].
pub const OPEN_ITEMS_RECORD_KIND: &str = "open_items";

/// Highest layout revision Steady stores: `2^53 - 1`, so every revision stays exact as a
/// TypeScript `number`.
pub const MAX_LAYOUT_REVISION: u64 = (1u64 << 53) - 1;

/// A Project's Open items in the Environment index, under [`OPEN_ITEMS_RECORD_KIND`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct OpenItemsRecord {
    /// The Project these Open items belong to.
    pub project_id: ProjectId,
    /// Open Threads in this Project, in order.
    #[serde(default)]
    pub threads: Vec<ThreadId>,
    /// Open non-ephemeral Terminals in this Project, in order.
    #[serde(default)]
    pub terminals: Vec<TerminalId>,
    /// Each open Thread's Tab and Pane layout, keyed by Thread id.
    #[serde(default)]
    pub layouts: BTreeMap<ThreadId, ThreadLayout>,
}

impl OpenItemsRecord {
    /// An empty Open items record for `project_id`.
    pub fn empty(project_id: ProjectId) -> Self {
        Self {
            project_id,
            threads: Vec::new(),
            terminals: Vec::new(),
            layouts: BTreeMap::new(),
        }
    }
}
