//! Where the Panes of a Tab go, and which one is next to which. A layout document and the Tab's area
//! go in, and rectangles and neighbours come out, as do the edits that move the borders between
//! Panes. Nothing here draws a Pane.
//!
//! Every Terminal's Pane has a border of one row along its top, which is where its state shows. One
//! that has another Pane at its left also has a border of one column there.

use std::cmp::Reverse;

use ratatui::layout::{Position, Rect};
use serde::{Deserialize, Serialize};
use stead_protocol::layout::{
    LayoutNode, LayoutOp, SplitDirection, TabId, TabKind, ThreadLayout, Weight,
};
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

/// A border between two parts of a split of a terminal Tab, which can be moved. It is named as
/// [`LayoutOp::SetWeights`] names parts, so it is found again after other Panes have come or gone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Border {
    /// Which way the split runs: `Beside` for a border that is a column, `Below` for a row.
    pub split: SplitDirection,
    /// A Terminal in the part before it.
    pub before: TerminalId,
    /// A Terminal in the part after it.
    pub after: TerminalId,
}

/// A split of a terminal Tab, and where its parts go.
struct PlacedSplit<'a> {
    direction: SplitDirection,
    parts: Vec<(f64, &'a Node, Rect)>,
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
        if let Some(pane) = self.adjacent(tab, from, towards) {
            return Some(Neighbour {
                tab: tab.cloned(),
                pane,
            });
        }
        let panes = self.unzoomed(tab);
        let area = panes.iter().find(|it| it.pane == *from)?.area;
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

    /// The Pane of this Tab that is next to this one in a direction, without going around its
    /// edge or to another Tab.
    pub fn adjacent(&self, tab: Option<&TabId>, from: &Pane, towards: Direction) -> Option<Pane> {
        let panes = self.unzoomed(tab);
        let area = panes.iter().find(|it| it.pane == *from)?.area;
        let others = panes.iter().filter(|it| it.pane != *from);
        nearest(area, others, towards).map(|next| next.pane.clone())
    }

    /// The border that moves when the Pane of this Terminal is resized along `split`: the one after
    /// it, or for a last part the one before it. It is of the innermost split that runs that way.
    pub fn border_of(
        &self,
        tab: Option<&TabId>,
        pane: &TerminalId,
        split: SplitDirection,
    ) -> Option<Border> {
        let root = self.root(Some(tab?))?;
        let mut border = None;
        // Outer splits come first, so the last one found is the innermost.
        for placed in self.splits(&root) {
            let at = placed.parts.iter().position(|(_, node, _)| node.has(pane));
            let Some(at) = at.filter(|_| placed.direction == split) else {
                continue;
            };
            let other = |at: usize| placed.parts[at].1.first_terminal().cloned();
            let found = if at + 1 < placed.parts.len() {
                (Some(pane.clone()), other(at + 1))
            } else {
                (at.checked_sub(1).and_then(other), Some(pane.clone()))
            };
            if let (Some(before), Some(after)) = found {
                border = Some(Border {
                    split,
                    before,
                    after,
                });
            }
        }
        border
    }

    /// The border that is at this place of a terminal Tab, if one is that can be moved.
    pub fn border_at(&self, tab: Option<&TabId>, at: Position) -> Option<Border> {
        let tab = Some(tab?);
        // The one that the Pane there draws. Where a column crosses a row, that is the column.
        let panes = self.unzoomed(tab);
        let pane = panes.iter().find(|it| it.area.contains(at))?;
        let direction = if pane.left.contains(at) {
            SplitDirection::Beside
        } else if pane.top.contains(at) {
            SplitDirection::Below
        } else {
            return None;
        };
        let root = self.root(tab)?;
        let splits = self.splits(&root).into_iter();
        let mut splits = splits.filter(|split| split.direction == direction);
        splits.find_map(|split| {
            let whole = split.parts.iter().map(|(.., area)| *area);
            let whole = whole.reduce(Rect::union)?;
            split.parts.windows(2).find_map(|pair| {
                let [(_, before, _), (_, after, area)] = pair else {
                    return None;
                };
                let is_on = whole.contains(at)
                    && match direction {
                        SplitDirection::Beside => at.x == area.x,
                        SplitDirection::Below => at.y == area.y,
                    };
                is_on.then(|| {
                    Some(Border {
                        split: direction,
                        before: before.first_terminal()?.clone(),
                        after: after.first_terminal()?.clone(),
                    })
                })?
            })
        })
    }

    /// The edit that moves a border by this many columns or rows, towards the right or down if
    /// positive. It stops where a part would get less than it needs to show each of its Panes, and
    /// there is none if the border can't move at all, or has gone.
    pub fn move_border(&self, tab: Option<&TabId>, border: &Border, by: i32) -> Option<LayoutOp> {
        let root = self.root(Some(tab?))?;
        let splits = self.splits(&root);
        let (split, at) = find_border(&splits, border)?;
        let along = |area: &Rect| match split.direction {
            SplitDirection::Beside => area.width,
            SplitDirection::Below => area.height,
        };
        let sizes: Vec<u16> = split.parts.iter().map(|(.., area)| along(area)).collect();
        let total: u16 = sizes.iter().sum();
        // Without room for a row or column of each, a weight doesn't say what shows.
        if usize::from(total) < usize::from(LEAST) * sizes.len() {
            return None;
        }
        let spare = |at: usize| {
            let least = split.parts[at].1.least(split.direction);
            i32::from(sizes[at].saturating_sub(least))
        };
        let by = by.clamp(-spare(at), spare(at + 1));
        if by == 0 {
            return None;
        }
        let mut wanted = sizes.clone();
        wanted[at] = u16::try_from(i32::from(wanted[at]) + by).ok()?;
        wanted[at + 1] = u16::try_from(i32::from(wanted[at + 1]) - by).ok()?;
        let weights = weights_for(split, &sizes, &wanted, total, at)?;
        let weights = weights.into_iter().map(|(at, weight)| {
            let node = split.parts[at].1;
            Some((node.first_terminal()?.clone(), Weight::new(weight)?))
        });
        Some(LayoutOp::SetWeights {
            split: split.direction,
            weights: weights.collect::<Option<_>>()?,
        })
    }

    /// The edit that moves a border to this place, as far as it can go.
    pub fn drag_border(
        &self,
        tab: Option<&TabId>,
        border: &Border,
        to: Position,
    ) -> Option<LayoutOp> {
        let root = self.root(Some(tab?))?;
        let splits = self.splits(&root);
        let (split, at) = find_border(&splits, border)?;
        let (_, _, after) = split.parts[at + 1];
        let by = match split.direction {
            SplitDirection::Beside => i32::from(to.x) - i32::from(after.x),
            SplitDirection::Below => i32::from(to.y) - i32::from(after.y),
        };
        self.move_border(tab, border, by)
    }

    /// The splits of what a Tab holds, the outer ones first.
    fn splits<'a>(&self, root: &'a Node) -> Vec<PlacedSplit<'a>> {
        let mut splits = Vec::new();
        let mut rest = vec![(root, self.area)];
        while let Some((node, area)) = rest.pop() {
            let Node::Split(direction, children) = node else {
                continue;
            };
            let areas = parts_of(area, *direction, children);
            let parts = children.iter().zip(areas);
            let parts: Vec<_> = parts
                .map(|((weight, node), area)| (*weight, node, area))
                .collect();
            rest.extend(parts.iter().rev().map(|(_, node, area)| (*node, *area)));
            splits.push(PlacedSplit {
                direction: *direction,
                parts,
            });
        }
        splits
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
        let areas = parts_of(area, direction, &children);
        for ((_, child), part) in children.into_iter().zip(areas) {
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

impl Node {
    /// Whether the Pane of this Terminal is in it.
    fn has(&self, terminal: &TerminalId) -> bool {
        match self {
            Self::Pane(pane) => matches!(pane, Pane::Terminal(id) if id == terminal),
            Self::Split(_, children) => children.iter().any(|(_, child)| child.has(terminal)),
        }
    }

    /// The Terminal of its first Pane, if that shows one.
    fn first_terminal(&self) -> Option<&TerminalId> {
        match self {
            Self::Pane(Pane::Terminal(id)) => Some(id),
            Self::Pane(Pane::Conversation | Pane::Placeholder) => None,
            Self::Split(_, children) => children.first()?.1.first_terminal(),
        }
    }

    /// The columns or rows along `direction` that it needs for each of its Panes to show.
    fn least(&self, direction: SplitDirection) -> u16 {
        match self {
            Self::Pane(_) => LEAST,
            Self::Split(its, children) => {
                let parts = children.iter().map(|(_, child)| child.least(direction));
                if *its == direction {
                    parts.fold(0, u16::saturating_add)
                } else {
                    parts.max().unwrap_or(LEAST)
                }
            }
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

/// Where the parts of a split of `area` go.
fn parts_of(area: Rect, direction: SplitDirection, children: &[(f64, Node)]) -> Vec<Rect> {
    let weights: Vec<f64> = children.iter().map(|(weight, _)| *weight).collect();
    let length = match direction {
        SplitDirection::Beside => area.width,
        SplitDirection::Below => area.height,
    };
    let mut rest = area;
    let parts = shares(length, &weights).into_iter().map(|share| {
        let part;
        (part, rest) = cut(rest, direction, share);
        part
    });
    parts.collect()
}

/// The split that has `border`, and the place of the part before it.
fn find_border<'a, 'b>(
    splits: &'b [PlacedSplit<'a>],
    border: &Border,
) -> Option<(&'b PlacedSplit<'a>, usize)> {
    splits.iter().find_map(|split| {
        let of = |terminal| {
            split
                .parts
                .iter()
                .position(|(_, node, _)| node.has(terminal))
        };
        let (before, after) = (of(&border.before)?, of(&border.after)?);
        (split.direction == border.split && before + 1 == after).then_some((split, before))
    })
}

/// The weights to set, by the place of their parts, so that the parts of `split` get the sizes
/// `wanted` in place of `sizes`, where the border after the part at `at` moves.
fn weights_for(
    split: &PlacedSplit<'_>,
    sizes: &[u16],
    wanted: &[u16],
    total: u16,
    at: usize,
) -> Option<Vec<(usize, f64)>> {
    let mut weights: Vec<f64> = split.parts.iter().map(|(weight, ..)| *weight).collect();
    // Keeping the sum of the two leaves the other parts as they are, on every screen.
    let sum = weights[at] + weights[at + 1];
    let pair = f64::from(sizes[at]) + f64::from(sizes[at + 1]);
    let first = sum * f64::from(wanted[at]) / pair;
    let second = sum - first;
    if first > 0.0 && second > 0.0 {
        weights[at] = first;
        weights[at + 1] = second;
        if shares(total, &weights) == wanted {
            return Some(vec![(at, first), (at + 1, second)]);
        }
    }
    // A part that has the least it can, or rounding, gets in the way. The sizes themselves as
    // weights give exactly these sizes.
    let all = wanted.iter().map(|&size| f64::from(size)).enumerate();
    Some(all.collect())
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
