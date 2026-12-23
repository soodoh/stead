//! What names and measures a Terminal. Its output, input and resizes go through
//! [`stream`](crate::stream#the-terminal-stream).

use std::num::NonZeroU16;

use serde::{Deserialize, Serialize};

use crate::string_id::string_id;

string_id!(
    /// A Steady-assigned Terminal id.
    #[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
    TerminalId
);

/// A size in character cells: a Terminal's, or that of a View of one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct TerminalSize {
    /// How many columns wide it is.
    pub columns: NonZeroU16,
    /// How many rows high it is.
    pub rows: NonZeroU16,
}

impl TerminalSize {
    /// The size of `columns` by `rows`, or `None` when either is 0.
    pub fn new(columns: u16, rows: u16) -> Option<Self> {
        Some(Self {
            columns: NonZeroU16::new(columns)?,
            rows: NonZeroU16::new(rows)?,
        })
    }
}
