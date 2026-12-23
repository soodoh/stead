//! [`ThreadLayout::validate`]: the rules every layout document keeps.

use std::collections::HashSet;
use std::fmt;

use super::{LayoutNode, MAX_SPLIT_DEPTH, TabId, TabKind, TerminalId, ThreadLayout};

/// A rule a [`ThreadLayout`] breaks.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LayoutViolation {
    /// Two Tabs have this id.
    DuplicateTab(TabId),
    /// The Terminal appears more than once.
    DuplicateTerminal(TerminalId),
    /// The caller doesn't allow this Terminal.
    TerminalNotAllowed(TerminalId),
    /// A split in this Tab has fewer than two children.
    TooFewChildren(TabId),
    /// A child of a split in this Tab has a weight that isn't above zero.
    WeightNotPositive(TabId),
    /// This Tab nests more than [`MAX_SPLIT_DEPTH`] splits.
    TooDeep(TabId),
}

impl fmt::Display for LayoutViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateTab(tab) => write!(f, "two Tabs have the id {tab}"),
            Self::DuplicateTerminal(terminal) => {
                write!(f, "Terminal {terminal} appears more than once")
            }
            Self::TerminalNotAllowed(terminal) => {
                write!(f, "Terminal {terminal} isn't allowed")
            }
            Self::TooFewChildren(tab) => {
                write!(f, "a split in Tab {tab} has fewer than two children")
            }
            Self::WeightNotPositive(tab) => {
                write!(f, "a split in Tab {tab} has a weight that isn't above zero")
            }
            Self::TooDeep(tab) => {
                write!(f, "Tab {tab} nests more than {MAX_SPLIT_DEPTH} splits")
            }
        }
    }
}

impl std::error::Error for LayoutViolation {}

impl ThreadLayout {
    /// Checks the rules the document's types don't already keep, and returns the first one it
    /// breaks:
    ///
    /// - every Tab's id is unique;
    /// - every split has at least two children, each with a weight above zero, and at most
    ///   [`MAX_SPLIT_DEPTH`] splits are nested;
    /// - every Terminal appears once, and is one that `allowed` accepts.
    ///
    /// `allowed` checks what the document can't show: that a Terminal is this Thread's and
    /// isn't ephemeral. A caller that can't tell passes `|_| true`.
    ///
    /// The types keep the rest: the conversation Pane holds one Terminal and can't split, and
    /// a terminal Tab has at least one Pane. Of a Tab of an unknown kind, only the id is
    /// checked.
    pub fn validate(
        &self,
        mut allowed: impl FnMut(&TerminalId) -> bool,
    ) -> Result<(), LayoutViolation> {
        let mut tabs = HashSet::new();
        for tab in &self.tabs {
            if !tabs.insert(&tab.id) {
                return Err(LayoutViolation::DuplicateTab(tab.id.clone()));
            }
            if let TabKind::Terminal { root, .. } = &tab.kind {
                validate_node(root, &tab.id, 0)?;
            }
        }
        let mut terminals = HashSet::new();
        for terminal in self.terminals() {
            if !terminals.insert(terminal) {
                return Err(LayoutViolation::DuplicateTerminal(terminal.clone()));
            }
            if !allowed(terminal) {
                return Err(LayoutViolation::TerminalNotAllowed(terminal.clone()));
            }
        }
        Ok(())
    }
}

/// Checks the splits in `node`, which is inside `depth` splits of `tab`.
fn validate_node(node: &LayoutNode, tab: &TabId, depth: usize) -> Result<(), LayoutViolation> {
    let LayoutNode::Split(split) = node else {
        return Ok(());
    };
    if depth == MAX_SPLIT_DEPTH {
        return Err(LayoutViolation::TooDeep(tab.clone()));
    }
    if split.children.len() < 2 {
        return Err(LayoutViolation::TooFewChildren(tab.clone()));
    }
    for child in &split.children {
        if !child.weight.is_positive() {
            return Err(LayoutViolation::WeightNotPositive(tab.clone()));
        }
        validate_node(&child.node, tab, depth + 1)?;
    }
    Ok(())
}
