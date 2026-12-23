//! [`LayoutOp`]: the edits to a layout document, each a pure function from one document to the
//! next.

use std::collections::HashSet;
use std::fmt;

use serde_json::Map;

use super::{
    ConversationPane, LayoutNode, MAX_SPLIT_DEPTH, PaneNode, SplitChild, SplitDirection, SplitNode,
    Tab, TabId, TabKind, TerminalId, ThreadLayout, Weight,
};

/// An edit to a [`ThreadLayout`]. It names a Pane by the Terminal the Pane shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutOp {
    /// Opens a terminal Tab with one Pane.
    OpenTab {
        /// The new Tab's id.
        tab: TabId,
        /// The Terminal its Pane shows.
        terminal: TerminalId,
        /// Where it goes.
        position: TabPosition,
    },
    /// Splits a Pane of a terminal Tab in two, and gives half its area to a new Pane.
    ///
    /// In a split that already runs in `direction`, the new Pane joins that split. Elsewhere,
    /// a new split takes the Pane's place.
    SplitPane {
        /// The Pane to split.
        pane: TerminalId,
        /// Where the new Pane goes from it.
        direction: SplitDirection,
        /// The Terminal the new Pane shows.
        terminal: TerminalId,
    },
    /// Removes a Terminal and what showed it: its Pane, the conversation Pane or the Takeover
    /// Tab. A split left with one child gives way to that child, and a Tab left with no Pane
    /// closes.
    RemoveTerminal {
        /// The Terminal to remove.
        terminal: TerminalId,
    },
    /// Swaps two Panes, which may be in different Tabs. Splits and weights stay as they are.
    /// When one is the conversation Pane, the two swap only their Terminals.
    SwapPanes {
        /// One Pane.
        pane: TerminalId,
        /// The other Pane.
        with: TerminalId,
    },
    /// Moves a Pane, which may be the conversation Pane, to a new Tab after the Tab it was in.
    MovePaneToNewTab {
        /// The Pane to move.
        pane: TerminalId,
        /// The new Tab's id.
        tab: TabId,
    },
    /// Moves a Tab one place.
    MoveTab {
        /// The Tab to move.
        tab: TabId,
        /// Which way.
        direction: MoveDirection,
    },
    /// Sets the weights of children of one split.
    ///
    /// Splits have no id, so each child is named by any Pane in it. The split is the one that
    /// holds all the named Panes, each in a different child. That finds the same split again
    /// after Panes were split or removed. If a swap has brought the Panes together in a split
    /// that runs the other way, the operation is refused. Children it doesn't name keep their
    /// weight.
    SetWeights {
        /// Which way the split runs.
        split: SplitDirection,
        /// A Pane in each child to change, with that child's new weight. There are at least
        /// two.
        weights: Vec<(TerminalId, Weight)>,
    },
    /// Names a terminal Tab, or takes its name away.
    RenameTab {
        /// The Tab to rename.
        tab: TabId,
        /// The new name.
        name: Option<String>,
    },
    /// Gives the conversation Tab its terminal Pane, and shows it.
    SetConversationPane {
        /// The Terminal it shows.
        terminal: TerminalId,
    },
    /// Shows or hides the conversation Pane.
    ShowConversationPane {
        /// Whether it shows.
        visible: bool,
    },
    /// Adds the Takeover Tab, after every other Tab.
    AddTakeoverTab {
        /// The new Tab's id.
        tab: TabId,
        /// The Terminal the Harness's TUI runs in.
        terminal: TerminalId,
    },
    /// Removes the Takeover Tab.
    RemoveTakeoverTab {
        /// The Takeover Tab's id, so that this never removes a later Takeover's Tab.
        tab: TabId,
    },
}

/// Where a new Tab goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TabPosition {
    /// Right after the conversation Tab, before every Tab in the document.
    AfterConversation,
    /// Right after this Tab.
    After(TabId),
    /// After every other Tab.
    End,
}

/// Which way a Tab moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MoveDirection {
    /// Towards the conversation Tab.
    Left,
    /// Away from the conversation Tab.
    Right,
}

/// Why a [`LayoutOp`] doesn't apply to a document.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LayoutRefusal {
    /// The layout has no such Terminal.
    UnknownTerminal(TerminalId),
    /// The layout has no such Tab.
    UnknownTab(TabId),
    /// The Terminal to add is already in the layout.
    TerminalInUse(TerminalId),
    /// The new Tab's id is already another Tab's.
    TabInUse(TabId),
    /// The conversation Pane never splits. Its Terminal can move to a Tab, which can.
    ConversationPaneNeverSplits,
    /// The conversation Pane already holds a Terminal.
    ConversationPaneInUse,
    /// The conversation Tab has no terminal Pane to show or hide.
    NoConversationPane,
    /// The Takeover Tab's Pane never splits, swaps or moves.
    TakeoverPaneIsFixed,
    /// There is a Takeover Tab already.
    TakeoverTabExists,
    /// The Tab isn't a terminal Tab, so it has no name.
    NotTerminalTab(TabId),
    /// The Tab isn't the Takeover Tab.
    NotTakeoverTab(TabId),
    /// The Pane is the only one in its Tab, so it already has a Tab to itself.
    OnlyPane(TerminalId),
    /// The Tab is already the first or last, so it can't move that way.
    AtEdge(TabId),
    /// The Panes aren't in different children of one split that runs the given way.
    NotOneSplit,
    /// A weight isn't above zero.
    WeightNotPositive,
    /// The Pane is already inside [`MAX_SPLIT_DEPTH`] splits.
    TooDeep(TerminalId),
}

impl fmt::Display for LayoutRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTerminal(terminal) => write!(f, "no Terminal {terminal} in the layout"),
            Self::UnknownTab(tab) => write!(f, "no Tab {tab} in the layout"),
            Self::TerminalInUse(terminal) => {
                write!(f, "Terminal {terminal} is already in the layout")
            }
            Self::TabInUse(tab) => write!(f, "there is already a Tab {tab}"),
            Self::ConversationPaneNeverSplits => {
                f.write_str("the conversation Tab's Pane can't be split; move it to a Tab first")
            }
            Self::ConversationPaneInUse => {
                f.write_str("the conversation Tab's Pane already holds a Terminal")
            }
            Self::NoConversationPane => f.write_str("the conversation Tab has no terminal Pane"),
            Self::TakeoverPaneIsFixed => {
                f.write_str("the Takeover Tab's Pane can't be split, swapped or moved")
            }
            Self::TakeoverTabExists => f.write_str("there is already a Takeover Tab"),
            Self::NotTerminalTab(tab) => write!(f, "Tab {tab} isn't a terminal Tab"),
            Self::NotTakeoverTab(tab) => write!(f, "Tab {tab} isn't the Takeover Tab"),
            Self::OnlyPane(terminal) => {
                write!(f, "the Pane of Terminal {terminal} already has its own Tab")
            }
            Self::AtEdge(tab) => write!(f, "Tab {tab} can't move further that way"),
            Self::NotOneSplit => {
                f.write_str("the Panes aren't in different parts of one split that runs that way")
            }
            Self::WeightNotPositive => f.write_str("a weight must be above zero"),
            Self::TooDeep(terminal) => write!(
                f,
                "the Pane of Terminal {terminal} is already inside {MAX_SPLIT_DEPTH} splits"
            ),
        }
    }
}

impl std::error::Error for LayoutRefusal {}

/// What [`LayoutOp::reapply`] made of an operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reapplied {
    /// It still applies, and gives this document, which is to be sent.
    Changed(ThreadLayout),
    /// The newer document already is what the operation gives, so there is nothing to send.
    Unchanged,
    /// It no longer applies, for example because its Pane or Tab is gone. The newer document
    /// stands.
    Dropped(LayoutRefusal),
}

impl LayoutOp {
    /// Applies the operation to `layout`, which is valid, and returns the new document, which
    /// is valid too. The revision stays as it was, for Steady to raise.
    pub fn apply(&self, layout: &ThreadLayout) -> Result<ThreadLayout, LayoutRefusal> {
        let mut next = layout.clone();
        match self {
            Self::OpenTab {
                tab,
                terminal,
                position,
            } => {
                next.check_new_tab(tab)?;
                next.check_new_terminal(terminal)?;
                let at = match position {
                    TabPosition::AfterConversation => 0,
                    TabPosition::After(tab) => next.tab_index(tab)? + 1,
                    TabPosition::End => next.tabs.len(),
                };
                next.tabs
                    .insert(at, Tab::terminal(tab, PaneNode::new(terminal)));
            }
            Self::SplitPane {
                pane,
                direction,
                terminal,
            } => {
                next.check_new_terminal(terminal)?;
                match next.place(pane)? {
                    Place::Conversation => {
                        return Err(LayoutRefusal::ConversationPaneNeverSplits);
                    }
                    Place::Takeover => return Err(LayoutRefusal::TakeoverPaneIsFixed),
                    Place::Tab { root, .. } => root.split_pane(pane, *direction, terminal, 0)?,
                }
            }
            Self::RemoveTerminal { terminal } => {
                next.place(terminal)?;
                next.remove(terminal);
            }
            Self::SwapPanes { pane, with } => next.swap(pane, with)?,
            Self::MovePaneToNewTab { pane, tab } => {
                next.check_new_tab(tab)?;
                let moved = next.tab_pane(pane)?.unwrap_or_else(|| PaneNode::new(pane));
                let at = match next.place(pane)? {
                    Place::Tab {
                        root: LayoutNode::Pane(_),
                        ..
                    } => return Err(LayoutRefusal::OnlyPane(pane.clone())),
                    Place::Tab { index, .. } => index + 1,
                    Place::Conversation => 0,
                    Place::Takeover => return Err(LayoutRefusal::TakeoverPaneIsFixed),
                };
                next.remove(pane);
                next.tabs.insert(at, Tab::terminal(tab, moved));
            }
            Self::MoveTab { tab, direction } => {
                let from = next.tab_index(tab)?;
                let to = match direction {
                    MoveDirection::Left => from.checked_sub(1),
                    MoveDirection::Right => Some(from + 1).filter(|&to| to < next.tabs.len()),
                }
                .ok_or_else(|| LayoutRefusal::AtEdge(tab.clone()))?;
                next.tabs.swap(from, to);
            }
            Self::SetWeights { split, weights } => next.set_weights(*split, weights)?,
            Self::RenameTab { tab, name: new } => {
                let at = next.tab_index(tab)?;
                match &mut next.tabs[at].kind {
                    TabKind::Terminal { name, .. } => name.clone_from(new),
                    TabKind::Takeover { .. } => {
                        return Err(LayoutRefusal::NotTerminalTab(tab.clone()));
                    }
                }
            }
            Self::SetConversationPane { terminal } => {
                if next.conversation_pane.is_some() {
                    return Err(LayoutRefusal::ConversationPaneInUse);
                }
                next.check_new_terminal(terminal)?;
                next.conversation_pane = Some(ConversationPane {
                    terminal: terminal.clone(),
                    visible: true,
                    extra: Map::new(),
                });
            }
            Self::ShowConversationPane { visible } => {
                next.conversation_pane
                    .as_mut()
                    .ok_or(LayoutRefusal::NoConversationPane)?
                    .visible = *visible;
            }
            Self::AddTakeoverTab { tab, terminal } => {
                if next.tabs.iter().any(Tab::is_takeover) {
                    return Err(LayoutRefusal::TakeoverTabExists);
                }
                next.check_new_tab(tab)?;
                next.check_new_terminal(terminal)?;
                next.tabs.push(Tab {
                    id: tab.clone(),
                    kind: TabKind::Takeover {
                        terminal: terminal.clone(),
                        extra: Map::new(),
                    },
                });
            }
            Self::RemoveTakeoverTab { tab } => {
                let at = next.tab_index(tab)?;
                if !next.tabs[at].is_takeover() {
                    return Err(LayoutRefusal::NotTakeoverTab(tab.clone()));
                }
                next.tabs.remove(at);
            }
        }
        Ok(next)
    }

    /// Applies the operation again after a conflict: `latest` is the document that Steady
    /// stored since the one the operation was first applied to.
    pub fn reapply(&self, latest: &ThreadLayout) -> Reapplied {
        match self.apply(latest) {
            Ok(next) if next == *latest => Reapplied::Unchanged,
            Ok(next) => Reapplied::Changed(next),
            Err(refusal) => Reapplied::Dropped(refusal),
        }
    }
}

/// Where a Terminal is in a layout.
enum Place<'a> {
    Conversation,
    Tab {
        index: usize,
        root: &'a mut LayoutNode,
    },
    Takeover,
}

impl ThreadLayout {
    fn check_new_tab(&self, tab: &TabId) -> Result<(), LayoutRefusal> {
        match self.tab_index(tab) {
            Ok(_) => Err(LayoutRefusal::TabInUse(tab.clone())),
            Err(_) => Ok(()),
        }
    }

    fn check_new_terminal(&self, terminal: &TerminalId) -> Result<(), LayoutRefusal> {
        if self.terminals().contains(&terminal) {
            return Err(LayoutRefusal::TerminalInUse(terminal.clone()));
        }
        Ok(())
    }

    fn tab_index(&self, tab: &TabId) -> Result<usize, LayoutRefusal> {
        self.tabs
            .iter()
            .position(|other| other.id == *tab)
            .ok_or_else(|| LayoutRefusal::UnknownTab(tab.clone()))
    }

    fn place(&mut self, terminal: &TerminalId) -> Result<Place<'_>, LayoutRefusal> {
        if let Some(pane) = &self.conversation_pane
            && pane.terminal == *terminal
        {
            return Ok(Place::Conversation);
        }
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            match &mut tab.kind {
                TabKind::Terminal { root, .. } if root.pane(terminal).is_some() => {
                    return Ok(Place::Tab { index, root });
                }
                TabKind::Takeover { terminal: held, .. } if held == terminal => {
                    return Ok(Place::Takeover);
                }
                _ => {}
            }
        }
        Err(LayoutRefusal::UnknownTerminal(terminal.clone()))
    }

    /// Removes `terminal` wherever it is, with the splits and the Tab that leaves empty.
    fn remove(&mut self, terminal: &TerminalId) {
        self.conversation_pane
            .take_if(|pane| pane.terminal == *terminal);
        self.tabs.retain_mut(|tab| match &mut tab.kind {
            TabKind::Terminal { root, .. } => match root.clone().without(terminal) {
                Some(rest) => {
                    *root = rest;
                    true
                }
                None => false,
            },
            TabKind::Takeover { terminal: held, .. } => held != terminal,
        });
    }

    fn swap(&mut self, pane: &TerminalId, with: &TerminalId) -> Result<(), LayoutRefusal> {
        let (first, second) = (self.tab_pane(pane)?, self.tab_pane(with)?);
        // The conversation Pane is no `PaneNode`, so with it only the Terminals change places,
        // and the fields this build doesn't know stay where they are.
        let both_in_tabs = first.is_some() && second.is_some();
        let first = first.unwrap_or_else(|| PaneNode::new(pane));
        let second = second.unwrap_or_else(|| PaneNode::new(with));
        let replacement_for = |held: &TerminalId| {
            if held == pane {
                Some(&second)
            } else if held == with {
                Some(&first)
            } else {
                None
            }
        };
        if let Some(slot) = &mut self.conversation_pane
            && let Some(other) = replacement_for(&slot.terminal)
        {
            slot.terminal.clone_from(&other.pane);
        }
        for tab in &mut self.tabs {
            let TabKind::Terminal { root, .. } = &mut tab.kind else {
                continue;
            };
            for slot in root.panes_mut() {
                match replacement_for(&slot.pane) {
                    Some(other) if both_in_tabs => slot.clone_from(other),
                    Some(other) => slot.pane.clone_from(&other.pane),
                    None => {}
                }
            }
        }
        Ok(())
    }

    /// The Pane of `terminal` in a terminal Tab, or `None` when it is the conversation Pane.
    fn tab_pane(&mut self, terminal: &TerminalId) -> Result<Option<PaneNode>, LayoutRefusal> {
        match self.place(terminal)? {
            Place::Conversation => Ok(None),
            Place::Tab { root, .. } => Ok(root.pane(terminal).cloned()),
            Place::Takeover => Err(LayoutRefusal::TakeoverPaneIsFixed),
        }
    }

    fn set_weights(
        &mut self,
        direction: SplitDirection,
        weights: &[(TerminalId, Weight)],
    ) -> Result<(), LayoutRefusal> {
        if weights.iter().any(|(_, weight)| !weight.is_positive()) {
            return Err(LayoutRefusal::WeightNotPositive);
        }
        for (pane, _) in weights {
            self.place(pane)?;
        }
        let (first, _) = weights.first().ok_or(LayoutRefusal::NotOneSplit)?;
        match self.place(first)? {
            Place::Tab { root, .. } => root.set_weights(direction, weights),
            Place::Conversation | Place::Takeover => Err(LayoutRefusal::NotOneSplit),
        }
    }
}

impl Tab {
    /// A terminal Tab holding only `pane`.
    fn terminal(id: &TabId, pane: PaneNode) -> Self {
        Self {
            id: id.clone(),
            kind: TabKind::Terminal {
                name: None,
                root: LayoutNode::Pane(pane),
                extra: Map::new(),
            },
        }
    }

    fn is_takeover(&self) -> bool {
        matches!(self.kind, TabKind::Takeover { .. })
    }
}

impl PaneNode {
    fn new(terminal: &TerminalId) -> Self {
        Self {
            pane: terminal.clone(),
            extra: Map::new(),
        }
    }
}

impl SplitChild {
    fn new(weight: Weight, pane: PaneNode) -> Self {
        Self {
            weight,
            node: LayoutNode::Pane(pane),
            extra: Map::new(),
        }
    }
}

impl LayoutNode {
    fn pane(&self, terminal: &TerminalId) -> Option<&PaneNode> {
        self.panes().into_iter().find(|pane| pane.pane == *terminal)
    }

    fn panes_mut(&mut self) -> Vec<&mut PaneNode> {
        match self {
            Self::Pane(pane) => vec![pane],
            Self::Split(split) => split
                .children
                .iter_mut()
                .flat_map(|child| child.node.panes_mut())
                .collect(),
        }
    }

    /// The node without the Pane of `terminal`, or `None` when that leaves nothing. A split
    /// left with one child becomes that child, in the split's own place and with its weight.
    fn without(self, terminal: &TerminalId) -> Option<Self> {
        match self {
            Self::Pane(pane) => (pane.pane != *terminal).then_some(Self::Pane(pane)),
            Self::Split(mut split) => {
                split.children = split
                    .children
                    .into_iter()
                    .filter_map(|child| {
                        Some(SplitChild {
                            node: child.node.without(terminal)?,
                            ..child
                        })
                    })
                    .collect();
                if split.children.len() > 1 {
                    return Some(Self::Split(split));
                }
                split.children.pop().map(|child| child.node)
            }
        }
    }

    /// Splits the Pane of `target`, in this node inside `depth` splits. Does nothing when the
    /// node doesn't hold it.
    fn split_pane(
        &mut self,
        target: &TerminalId,
        direction: SplitDirection,
        terminal: &TerminalId,
        depth: usize,
    ) -> Result<(), LayoutRefusal> {
        let split = match self {
            Self::Pane(pane) => {
                if pane.pane != *target {
                    return Ok(());
                }
                if depth == MAX_SPLIT_DEPTH {
                    return Err(LayoutRefusal::TooDeep(target.clone()));
                }
                let children = vec![
                    SplitChild::new(Weight::ONE, pane.clone()),
                    SplitChild::new(Weight::ONE, PaneNode::new(terminal)),
                ];
                *self = Self::Split(SplitNode {
                    split: direction,
                    children,
                    extra: Map::new(),
                });
                return Ok(());
            }
            Self::Split(split) => split,
        };
        let at = split.children.iter().position(
            |child| matches!(&child.node, LayoutNode::Pane(pane) if pane.pane == *target),
        );
        if split.split == direction
            && let Some(at) = at
        {
            let half = Weight(split.children[at].weight.0 / 2.0);
            // Half of the smallest number there is rounds to zero. Such a Pane gets its own split.
            if half.is_positive() {
                split.children[at].weight = half;
                let new = SplitChild::new(half, PaneNode::new(terminal));
                split.children.insert(at + 1, new);
                return Ok(());
            }
        }
        split.children.iter_mut().try_for_each(|child| {
            child
                .node
                .split_pane(target, direction, terminal, depth + 1)
        })
    }

    /// Sets the weights in the split that holds each named Pane in a different child.
    fn set_weights(
        &mut self,
        direction: SplitDirection,
        weights: &[(TerminalId, Weight)],
    ) -> Result<(), LayoutRefusal> {
        let Self::Split(split) = self else {
            return Err(LayoutRefusal::NotOneSplit);
        };
        let children = weights
            .iter()
            .map(|(pane, _)| {
                split
                    .children
                    .iter()
                    .position(|child| child.node.pane(pane).is_some())
            })
            .collect::<Option<Vec<_>>>()
            .ok_or(LayoutRefusal::NotOneSplit)?;
        let distinct = children.iter().collect::<HashSet<_>>().len();
        if distinct == 1 {
            return split.children[children[0]]
                .node
                .set_weights(direction, weights);
        }
        if distinct < children.len() || split.split != direction {
            return Err(LayoutRefusal::NotOneSplit);
        }
        for (child, (_, weight)) in children.into_iter().zip(weights) {
            split.children[child].weight = *weight;
        }
        Ok(())
    }
}
