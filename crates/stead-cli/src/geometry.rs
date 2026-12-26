//! Where the Panes of a Tab go, and which one is next to which. A layout document and the Tab's area
//! go in, and rectangles and neighbours come out. Nothing here draws a Pane.
//!
//! Every Terminal's Pane has a border of one row along its top, which is where its state shows. One
//! that has another Pane at its left also has a border of one column there.

use std::cmp::Reverse;

use ratatui::layout::Rect;
use serde::{Deserialize, Serialize};
use stead_protocol::layout::{LayoutNode, SplitDirection, TabId, TabKind, ThreadLayout};
use stead_protocol::terminal::TerminalId;

use crate::config::TerminalEdge;

/// How much of the height the conversation keeps over its Pane, and of the width beside it, out of a
/// hundred.
const CONVERSATION_HEIGHT: f64 = 60.0;
const CONVERSATION_WIDTH: f64 = 55.0;

/// A part of a split gets at least this much of its length, if there is that much for each: a border,
/// and one row or column in it.
const LEAST: u16 = 2;

/// A Pane, by what it shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pane {
    /// The conversation, in the conversation Tab.
    Conversation,
    /// This Terminal.
    Terminal(TerminalId),
    /// What stands in for a Tab of a kind that this `stead` doesn't know.
    Placeholder,
}

/// Which way to go from a Pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// To the left.
    Left,
    /// Down.
    Down,
    /// Up.
    Up,
    /// To the right.
    Right,
}

/// What the places of a Thread's Panes follow from. A Tab is named by its id, and the conversation
/// Tab by `None`.
#[derive(Clone, Copy, Debug)]
pub struct Geometry<'a> {
    /// How the Thread arranges its Terminals.
    pub layout: &'a ThreadLayout,
    /// The area of a Tab.
    pub area: Rect,
    /// Where the conversation's Pane goes from the conversation.
    pub side: SplitDirection,
    /// The Pane that covers its Tab, if one does.
    pub zoomed: Option<&'a Pane>,
    /// Where a move to the left or right goes at the edge of a Tab.
    pub edge: TerminalEdge,
}

/// Where a Pane goes. Its borders and what is in them make up its whole area.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacedPane {
    /// The Pane.
    pub pane: Pane,
    /// All of it, with its borders.
    pub area: Rect,
    /// Its border along the top, right of the one at its left. It is empty if it has none.
    pub top: Rect,
    /// Its border at the left, from the top to the bottom. It is empty if it has none.
    pub left: Rect,
    /// Where what it shows goes.
    pub inner: Rect,
}

/// A Pane, and the Tab it is in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Neighbour {
    /// The Tab.
    pub tab: Option<TabId>,
    /// The Pane.
    pub pane: Pane,
}

/// What a Tab holds, with the conversation as one of the Panes.
enum Node {
    Pane(Pane),
    Split(SplitDirection, Vec<(f64, Node)>),
}

impl Geometry<'_> {
    /// The Panes of this Tab that show, in order. A Tab that there isn't has none.
    pub fn panes(&self, tab: Option<&TabId>) -> Vec<PlacedPane> {
        let panes = self.unzoomed(tab);
        let zoomed = panes.iter().find(|it| Some(&it.pane) == self.zoomed);
        match zoomed {
            Some(zoomed) => vec![self.placed(zoomed.pane.clone(), self.area)],
            None => panes,
        }
    }

    /// The Pane that a move from this one goes to. A zoomed Pane has the neighbours that it would
    /// have without the zoom.
    pub fn neighbour(
        &self,
        tab: Option<&TabId>,
        from: &Pane,
        towards: Direction,
    ) -> Option<Neighbour> {
        let panes = self.unzoomed(tab);
        let area = panes.iter().find(|it| it.pane == *from)?.area;
        let others = || panes.iter().filter(|it| it.pane != *from);
        if let Some(next) = nearest(area, others(), towards) {
            return Some(Neighbour {
                tab: tab.cloned(),
                pane: next.pane.clone(),
            });
        }
        // Coming in from the other side.
        let outside = match towards {
            Direction::Left => Rect {
                x: self.area.right(),
                width: 0,
                ..area
            },
            Direction::Right => Rect {
                x: self.area.x,
                width: 0,
                ..area
            },
            Direction::Up => Rect {
                y: self.area.bottom(),
                height: 0,
                ..area
            },
            Direction::Down => Rect {
                y: self.area.y,
                height: 0,
                ..area
            },
        };
        match (self.edge, towards) {
            (TerminalEdge::Wrap, _) => {
                let next = nearest(outside, panes.iter(), towards)?;
                (next.pane != *from).then(|| Neighbour {
                    tab: tab.cloned(),
                    pane: next.pane.clone(),
                })
            }
            (TerminalEdge::Tab, _) => {
                let tab = self.tab_beside(tab, towards)?;
                let panes = self.unzoomed(tab);
                let next = nearest(outside, panes.iter(), towards)?;
                Some(Neighbour {
                    tab: tab.cloned(),
                    pane: next.pane.clone(),
                })
            }
        }
    }

    /// The Tab to the left or right of this one, if there is one. None is above or below.
    fn tab_beside(&self, tab: Option<&TabId>, towards: Direction) -> Option<Option<&TabId>> {
        let others = self.layout.tabs.iter().map(|tab| Some(&tab.id));
        let tabs: Vec<Option<&TabId>> = std::iter::once(None).chain(others).collect();
        let at = tabs.iter().position(|it| *it == tab)?;
        let to = match towards {
            Direction::Left => at.checked_sub(1)?,
            Direction::Right => at + 1,
            Direction::Up | Direction::Down => return None,
        };
        tabs.get(to).copied()
    }

    /// The Panes of a Tab, as they are without a zoom.
    fn unzoomed(&self, tab: Option<&TabId>) -> Vec<PlacedPane> {
        let mut panes = Vec::new();
        if let Some(root) = self.root(tab) {
            self.place(root, self.area, &mut panes);
        }
        panes
    }

    /// What a Tab holds, if there is such a Tab.
    fn root(&self, tab: Option<&TabId>) -> Option<Node> {
        let Some(id) = tab else {
            let pane = self.layout.conversation_pane.as_ref();
            let conversation = Node::Pane(Pane::Conversation);
            let Some(pane) = pane.filter(|pane| pane.visible) else {
                return Some(conversation);
            };
            let kept = match self.side {
                SplitDirection::Below => CONVERSATION_HEIGHT,
                SplitDirection::Beside => CONVERSATION_WIDTH,
            };
            let pane = Node::Pane(Pane::Terminal(pane.terminal.clone()));
            let children = vec![(kept, conversation), (100.0 - kept, pane)];
            return Some(Node::Split(self.side, children));
        };
        let tab = self.layout.tabs.iter().find(|tab| tab.id == *id)?;
        Some(match &tab.kind {
            TabKind::Terminal { root, .. } => Node::from(root),
            TabKind::Unknown { .. } => Node::Pane(Pane::Placeholder),
        })
    }

    fn place(&self, node: Node, area: Rect, panes: &mut Vec<PlacedPane>) {
        let (direction, children) = match node {
            Node::Pane(pane) => return panes.push(self.placed(pane, area)),
            Node::Split(direction, children) => (direction, children),
        };
        let weights: Vec<f64> = children.iter().map(|(weight, _)| *weight).collect();
        let length = match direction {
            SplitDirection::Beside => area.width,
            SplitDirection::Below => area.height,
        };
        let mut rest = area;
        for ((_, child), share) in children.into_iter().zip(shares(length, &weights)) {
            let part;
            (part, rest) = cut(rest, direction, share);
            self.place(child, part, panes);
        }
    }

    /// A Pane in this area, with the borders it has there.
    fn placed(&self, pane: Pane, area: Rect) -> PlacedPane {
        let has_borders = matches!(pane, Pane::Terminal(_));
        let left = Rect {
            width: u16::from(has_borders && area.x > self.area.x).min(area.width),
            ..area
        };
        let rest = Rect {
            x: left.right(),
            width: area.width - left.width,
            ..area
        };
        let top = Rect {
            height: u16::from(has_borders).min(area.height),
            ..rest
        };
        let inner = Rect {
            y: top.bottom(),
            height: rest.height - top.height,
            ..rest
        };
        PlacedPane {
            pane,
            area,
            top,
            left,
            inner,
        }
    }
}

impl From<&LayoutNode> for Node {
    fn from(node: &LayoutNode) -> Self {
        match node {
            LayoutNode::Pane(pane) => Self::Pane(Pane::Terminal(pane.pane.clone())),
            LayoutNode::Split(split) => {
                let children = split.children.iter();
                let children = children.map(|child| (child.weight.get(), Self::from(&child.node)));
                Self::Split(split.split, children.collect())
            }
        }
    }
}

/// The first `share` of the length of `area`, which `direction` runs along, and the rest of it.
fn cut(area: Rect, direction: SplitDirection, share: u16) -> (Rect, Rect) {
    let (mut part, mut rest) = (area, area);
    match direction {
        SplitDirection::Beside => {
            part.width = share;
            rest.x += share;
            rest.width -= share;
        }
        SplitDirection::Below => {
            part.height = share;
            rest.y += share;
            rest.height -= share;
        }
    }
    (part, rest)
}

/// The Pane that is closest to `from` in this direction. Of several, it is the one that is next to
/// the most of `from`, and then the first.
fn nearest<'a>(
    from: Rect,
    panes: impl Iterator<Item = &'a PlacedPane>,
    towards: Direction,
) -> Option<&'a PlacedPane> {
    let beyond = panes.filter_map(|placed| {
        let to = placed.area;
        let distance = match towards {
            Direction::Left => from.x.checked_sub(to.right()),
            Direction::Right => to.x.checked_sub(from.right()),
            Direction::Up => from.y.checked_sub(to.bottom()),
            Direction::Down => to.y.checked_sub(from.bottom()),
        }?;
        let shared = match towards {
            Direction::Left | Direction::Right => to
                .bottom()
                .min(from.bottom())
                .saturating_sub(to.y.max(from.y)),
            Direction::Up | Direction::Down => to
                .right()
                .min(from.right())
                .saturating_sub(to.x.max(from.x)),
        };
        Some((placed, (distance, Reverse(shared))))
    });
    let nearest = beyond.min_by_key(|(_, how_near)| *how_near);
    nearest.map(|(placed, _)| placed)
}

/// `length` divided by `weights`, which are above zero. The shares add up to all of it.
fn shares(length: u16, weights: &[f64]) -> Vec<u16> {
    let heaviest = weights.iter().copied().fold(0.0, f64::max);
    let weights: Vec<f64> = weights.iter().map(|weight| weight / heaviest).collect();
    let least = f64::from(LEAST);
    let has_room = usize::from(length) >= usize::from(LEAST) * weights.len();
    let mut is_least = vec![false; weights.len()];
    // What the others share, and by which weight.
    let mut rest = f64::from(length);
    let mut weight: f64 = weights.iter().sum();
    // Each that is raised to the least leaves less for the others, which may then need it too.
    while has_room
        && let Some(at) =
            (0..weights.len()).find(|&at| !is_least[at] && rest * weights[at] / weight < least)
    {
        is_least[at] = true;
        rest -= least;
        weight = (0..weights.len())
            .filter(|&at| !is_least[at])
            .map(|at| weights[at])
            .sum();
    }
    // Rounding where each one ends leaves no gap.
    let mut end = 0.0;
    let mut taken = 0;
    let shares = weights.iter().zip(is_least).map(|(it, is_least)| {
        end += if is_least { least } else { rest * it / weight };
        let share = (end.round() as u16).min(length) - taken;
        taken += share;
        share
    });
    shares.collect()
}
