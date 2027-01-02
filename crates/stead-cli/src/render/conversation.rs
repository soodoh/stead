//! The conversation: Thread log items in, rows out.
//!
//! [`folding`](super::folding) says which blocks there are, and each one is some rows here, most
//! with a mark in the first column. A long Thread is drawn many times a second while a Turn
//! streams, so only the blocks that show, and those below them, are drawn.

use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::Range;

use ratatui::layout::Size;
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use stead_protocol::thread_log::{
    HandoffReason, Item, ItemId, ItemKind, Items, Origin, ProfileSwitch, ThreadId, ThreadRelation,
    ToolKind, TurnId, TurnOutcome,
};

use super::folding::{
    Block, BlockId, BlockKind, Folds, Layout, Level, between, created, has_failed, has_other_cause,
    is_done, running_turn, thought_end, unread_messages,
};
use super::highlight::Colors;
use super::item_text::item_text;
use super::rows::{LINK, Row, cut, divider, gutter_of, marked, matches_in, notice, plain};
use super::stead;
use super::subagents::{Subagent, peek_at};
use super::tool_calls::{Call, Detail, summary_of, tool_call};
use super::{GUTTER, attachment, cards, gutter, markdown, match_style};
use crate::app::{Hit, OpenableFile, ThreadStatus, ViewState, approval_keys};
use crate::config::{CommandOutput, Conversation as Settings, ToolCalls};
use crate::copy_mode::{self, LineSource, Position, Start};
use crate::keymap::{Action, Context};
use crate::opener::LocalImage;
use crate::text::{counted, duration, one_line, outcome_name};

/// How far what is in an open block is from its left.
const INDENT: usize = 2;

/// How many lines of a thought show while the agent has it.
const LIVE_THOUGHT_LINES: usize = 3;

/// A row of the conversation, and the block it is in. A blank one between two blocks is in none.
pub(crate) struct Shown {
    pub(crate) row: Row,
    pub(crate) block: Option<BlockId>,
}

/// Where a block is, counted in rows from the end of the conversation.
pub(crate) struct Placed {
    pub(crate) id: BlockId,
    /// The open blocks it is in, from the outermost.
    pub(crate) around: Vec<BlockId>,
    /// Whether it is open, if it can be.
    pub(crate) open: Option<bool>,
    /// How many rows there are from its first one on.
    pub(crate) start: usize,
    /// How many rows come after it.
    pub(crate) end: usize,
}

/// The rows of the conversation that show in an area of this size, from its top. Only their code
/// gets its colours, which take the longest to find.
pub(crate) fn window(view: &ViewState<'_>, size: Size) -> Vec<Shown> {
    let conversation = Conversation::new(view, size);
    let height = usize::from(size.height);
    let (rows, total) = conversation.window(view.scroll, height);
    if rows.len() < height && total > rows.len() {
        // It is scrolled up past its first row.
        return conversation.window(total.saturating_sub(height), height).0;
    }
    rows
}

/// All rows of the conversation as they were at one moment, for copy mode and quick select.
#[derive(Debug)]
pub(crate) struct ConversationLines(Vec<Row>);

impl LineSource for ConversationLines {
    fn line_count(&self) -> usize {
        self.0.len()
    }

    fn line(&self, index: usize) -> Cow<'_, copy_mode::Line> {
        let before = index.checked_sub(1).map(|at| &self.0[at]);
        Cow::Owned(self.0[index].copy_line(before, self.0.get(index + 1)))
    }
}

/// All rows of the conversation as they are now, for copy mode or quick select to start on in an
/// area of this size, at the block that has the cursor.
pub(crate) fn lines(view: &ViewState<'_>, size: Size) -> (ConversationLines, Start) {
    let shown = window(view, size);
    let conversation = Conversation::new(view, size);
    let mut rows = Vec::new();
    for at in 0..conversation.layout.blocks.len() {
        let (blank, block) = conversation.block(at, Colors::On);
        rows.extend(blank);
        rows.extend(block);
    }
    for below in conversation.below() {
        rows.extend(below.blank);
        rows.extend(below.rows);
    }
    let top = rows.len().saturating_sub(view.scroll + shown.len());
    let block = cursor(view, &shown);
    let at = block.and_then(|id| shown.iter().position(|it| it.block.as_ref() == Some(id)));
    let line = top + at.unwrap_or_else(|| shown.len().saturating_sub(1));
    let lines = ConversationLines(rows);
    let column = if line < lines.line_count() {
        lines.line(line).first_character()
    } else {
        0
    };
    let cursor = Position { line, column };
    (lines, Start { top, cursor })
}

/// The block that has the cursor while these rows show: the one it was put on, or else the last.
pub(crate) fn cursor<'s>(view: &ViewState<'_>, shown: &'s [Shown]) -> Option<&'s BlockId> {
    let mut blocks = shown.iter().rev().filter_map(|shown| shown.block.as_ref());
    let chosen = blocks
        .clone()
        .find(|it| Some(*it) == view.folds.cursor.as_ref());
    // By itself it stays on what was said, above the cards.
    let said = || blocks.clone().find(|it| it.level != Level::PullRequest);
    chosen.or_else(said).or_else(|| blocks.next())
}

/// How many rows the conversation has at this size. It stops counting soon after `enough`.
pub(crate) fn height(view: &ViewState<'_>, size: Size, enough: usize) -> usize {
    let (_, total) = placed(view, size, enough);
    total
}

/// The blocks from the last one up, until they have `enough` rows, and one more. The number of rows
/// they have comes with them.
pub(crate) fn placed(view: &ViewState<'_>, size: Size, enough: usize) -> (Vec<Placed>, usize) {
    let conversation = Conversation::new(view, size);
    let mut placed = Vec::new();
    let mut count = 0;
    for below in conversation.below().into_iter().rev() {
        if let Some(id) = below.id {
            placed.push(Placed {
                id,
                around: Vec::new(),
                open: None,
                start: count + below.rows.len(),
                end: count,
            });
        }
        count += below.blank.len() + below.rows.len();
    }
    for at in (0..conversation.layout.blocks.len()).rev() {
        let is_enough = count >= enough;
        let (blank, rows) = conversation.block(at, Colors::Off);
        if !rows.is_empty() {
            let block = &conversation.layout.blocks[at];
            let around = block.around.iter();
            placed.push(Placed {
                id: conversation.id(block.level, block.at),
                around: around
                    .map(|(level, at)| conversation.id(*level, *at))
                    .collect(),
                open: block.open(),
                start: count + rows.len(),
                end: count,
            });
        }
        count += blank.len() + rows.len();
        if is_enough {
            break;
        }
    }
    (placed, count)
}

/// How many rows there are from the first one of this block on, if there is such a block.
pub(crate) fn start_of(view: &ViewState<'_>, size: Size, id: &BlockId) -> Option<usize> {
    let conversation = Conversation::new(view, size);
    let mut under = 0;
    for below in conversation.below().into_iter().rev() {
        if below.id.as_ref() == Some(id) {
            return Some(under + below.rows.len());
        }
        under += below.blank.len() + below.rows.len();
    }
    let blocks = &conversation.layout.blocks;
    let at = conversation.find(id)?;
    let rows = |at| {
        let (blank, rows) = conversation.block(at, Colors::Off);
        (blank.len(), rows.len())
    };
    let after = (at + 1..blocks.len()).map(rows);
    let after: usize = after.map(|(blank, rows)| blank + rows).sum();
    Some(under + after + rows(at).1)
}

/// The items that are in this block, if there is such a block.
pub(crate) fn inside(view: &ViewState<'_>, id: &BlockId) -> Vec<ItemId> {
    let conversation = Conversation::new(view, Size::default());
    let block = conversation.find(id);
    let block = block.map(|at| &conversation.layout.blocks[at]);
    block.map_or_else(Vec::new, |block| {
        conversation.layout.inside(block, conversation.items)
    })
}

/// The finished Turns and the runs of calls that are open, each with the items in it.
pub(crate) fn open_blocks(view: &ViewState<'_>) -> Vec<(BlockId, Vec<ItemId>)> {
    let conversation = Conversation::new(view, Size::default());
    let (layout, items) = (&conversation.layout, conversation.items);
    let open = layout.open_blocks().map(|block| {
        let id = conversation.id(block.level, block.at);
        (id, layout.inside(block, items))
    });
    open.collect()
}

/// What there is to copy of the block: what its item says, or what everything says that is folded
/// into it.
pub(crate) fn text_of(view: &ViewState<'_>, id: &BlockId) -> Option<String> {
    if id.level == Level::PullRequest {
        return Some(id.item.as_str().to_owned());
    }
    let conversation = Conversation::new(view, Size::default());
    let (layout, items) = (&conversation.layout, conversation.items);
    let block = &layout.blocks[conversation.find(id)?];
    let in_it: Vec<usize> = match &block.kind {
        BlockKind::Worked {
            work: _,
            items,
            open,
        } => {
            // The reply, and what else shows apart from it, has a block of its own outside.
            let around = (Level::Turn, block.at);
            let outside = layout.blocks.iter().filter(|it| {
                open.is_some() && it.level == Level::Item && !it.around.contains(&around)
            });
            let outside: HashSet<usize> = outside.map(|it| it.at).collect();
            let inside = items.iter().copied();
            inside.filter(|at| !outside.contains(at)).collect()
        }
        BlockKind::Calls { run, .. } => run.clone(),
        _ => vec![block.at],
    };
    let mut texts: Vec<String> = in_it
        .iter()
        .filter_map(|at| item_text(&items[*at]))
        .collect();
    // A Subagent's row shows what it reported too.
    if let ItemKind::SubagentStarted { subagent_id, .. } = &items[block.at].kind
        && block.level == Level::Item
        && is_done(&items[block.at])
    {
        let mut own = items
            .iter()
            .rev()
            .filter(|item| item.scope.as_ref() == Some(subagent_id));
        texts.extend(own.find_map(|item| match &item.kind {
            ItemKind::AssistantMessage { .. } => item_text(item),
            _ => None,
        }));
    }
    (!texts.is_empty()).then(|| texts.join("\n\n"))
}

/// The openable files (stored Attachments and found local images) that show in this block.
/// Collapsed foldable blocks and rewound items return none.
pub(crate) fn openable_files(view: &ViewState<'_>, id: &BlockId) -> Vec<OpenableFile> {
    if id.level != Level::Item {
        return Vec::new();
    }
    let conversation = Conversation::new(view, Size::default());
    let Some(at) = conversation.find(id) else {
        return Vec::new();
    };
    let block = &conversation.layout.blocks[at];
    let item = &conversation.items[block.at];
    if item.rewound_by.is_some() || block.open() == Some(false) {
        return Vec::new();
    }
    let rows = match &item.kind {
        ItemKind::UserMessage { attachments, .. } => {
            let mut image_number = 0;
            attachments
                .iter()
                .map(|attachment| {
                    attachment::message_row(attachment, &mut image_number, usize::MAX)
                })
                .collect::<Vec<_>>()
        }
        ItemKind::ToolCall { attachments, .. } => attachments
            .iter()
            .enumerate()
            .map(|(index, attachment)| attachment::tool_row(attachment, index + 1, usize::MAX))
            .collect(),
        ItemKind::AssistantMessage { text } => {
            let all = view.folds.found.contains(&item.id) || view.folds.is_held(&item.id);
            let (text, _) = conversation.so_far(item, text, all);
            markdown::local_images(text)
                .into_iter()
                .map(|image| {
                    let found = view
                        .local_image(&image.dest)
                        .cloned()
                        .unwrap_or(LocalImage::Missing);
                    attachment::local_image_row(&image.alt, &image.dest, &found, usize::MAX)
                })
                .collect()
        }
        _ => Vec::new(),
    };
    rows.into_iter()
        .filter_map(|row| {
            let target = row.clicks.into_iter().find_map(|(_, hit)| match hit {
                Hit::OpenFile(target) => Some(target),
                _ => None,
            })?;
            let label: String = row
                .line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            Some(OpenableFile { label, target })
        })
        .collect()
}

/// The outermost folded block that hides `item`, or some of what it says, with the items in it.
pub(crate) fn hiding(view: &ViewState<'_>, item: &ItemId) -> Option<(BlockId, Vec<ItemId>)> {
    let conversation = Conversation::new(view, Size::default());
    let (layout, items) = (&conversation.layout, conversation.items);
    let own = layout
        .blocks
        .iter()
        .find(|block| block.level == Level::Item && items[block.at].id == *item);
    let block = match own {
        Some(own) => {
            let hides = matches!(
                own.kind,
                BlockKind::Thought { open: false, .. } | BlockKind::Call { open: false, .. }
            );
            hides.then_some(own)?
        }
        None => layout.blocks.iter().find(|block| {
            block.open() == Some(false) && layout.inside(block, items).contains(item)
        })?,
    };
    let id = conversation.id(block.level, block.at);
    Some((id, layout.inside(block, items)))
}

/// Where a match is in the block of its item.
pub(crate) struct Match {
    pub(crate) placed: Placed,
    /// The row that it starts in.
    pub(crate) row: usize,
    /// Which of the block's matches it is.
    pub(crate) nth: usize,
}

/// Where the `nth` match for `query` in the block of `item` is, if the block shows.
pub(crate) fn match_of(
    view: &ViewState<'_>,
    size: Size,
    item: &ItemId,
    query: &str,
    nth: usize,
) -> Option<Match> {
    let (blocks, _) = placed(view, size, usize::MAX);
    let level = Level::Item;
    let item = item.clone();
    let id = BlockId { level, item };
    let placed = blocks.into_iter().find(|placed| placed.id == id)?;
    let conversation = Conversation::new(view, size);
    let (_, rows) = conversation.block(conversation.find(&id)?, Colors::Off);
    let matches = matches_in(&rows, query);
    // Cut off at this width, there may be fewer than were counted.
    let nth = nth.min(matches.len().saturating_sub(1));
    let row = matches.get(nth).and_then(|parts| parts.first());
    let row = row.map_or(0, |(row, _)| *row);
    Some(Match { placed, row, nth })
}

/// Whether find looks through this item.
fn is_searched(item: &Item) -> bool {
    matches!(
        item.kind,
        ItemKind::UserMessage { .. }
            | ItemKind::AssistantMessage { .. }
            | ItemKind::Reasoning { .. }
            | ItemKind::Plan { .. }
            | ItemKind::Notice { .. }
            | ItemKind::ToolCall { .. }
            | ItemKind::ApprovalRequest { .. }
            | ItemKind::Question { .. }
            | ItemKind::TodoList { .. }
            | ItemKind::SubagentStarted { .. }
    )
}

/// Every match for `query` in what the View has loaded, from the oldest, each as its item and
/// which of the matches in that item it is. They are counted in what the items show once find
/// goes to them, so that markers and escapes don't count and wrapped lines do.
pub(crate) fn matches(view: &ViewState<'_>, width: u16, query: &str) -> Vec<(ItemId, usize)> {
    let Some(find) = view.find.filter(|_| !query.is_empty()) else {
        return Vec::new();
    };
    let conversation = Conversation::new(view, Size::new(width, 0));
    let mut counted = find.counted.borrow_mut();
    let all = conversation.items;
    let unread = unread_messages(all).into_iter().map(|at| &all[at].id);
    let unread: HashSet<&ItemId> = unread.collect();
    let items = view
        .view_items()
        .filter(|item| is_searched(item) && !unread.contains(&item.id));
    let matches = items.flat_map(|item| {
        let known = counted.get(&item.id).filter(|(at, _)| *at == width);
        let count = known.map(|(_, count)| *count).unwrap_or_else(|| {
            let rows = conversation.all_of(item);
            let count = matches_in(&rows, query).len();
            counted.insert(item.id.clone(), (width, count));
            count
        });
        (0..count).map(|nth| (item.id.clone(), nth))
    });
    matches.collect()
}

/// The finished Turns that fold, each with whether it is open and the items in it.
pub(crate) fn turns(view: &ViewState<'_>) -> Vec<(BlockId, bool, Vec<ItemId>)> {
    let conversation = Conversation::new(view, Size::default());
    let (layout, items) = (&conversation.layout, conversation.items);
    let turns = layout.blocks.iter().filter(|it| it.level == Level::Turn);
    let turns = turns.filter_map(|block| {
        let id = conversation.id(block.level, block.at);
        Some((id, block.open()?, layout.inside(block, items)))
    });
    turns.collect()
}

/// The items in each finished Turn that is open.
pub(crate) fn open_turns(items: &Items, settings: &Settings, folds: &Folds) -> Vec<Vec<ItemId>> {
    let items = items.as_slice();
    let layout = Layout::new(items, settings, folds, None);
    let turns = layout.open_blocks().filter(|it| it.level == Level::Turn);
    turns.map(|block| layout.inside(block, items)).collect()
}

/// Opens the Turns that have any of `open` in them, which were open before older items were put in
/// front of them. A Turn is known by its first item, so it may be known by another one now.
pub(crate) fn open_turns_again(
    items: &Items,
    settings: &Settings,
    folds: &mut Folds,
    open: &[Vec<ItemId>],
) {
    let items = items.as_slice();
    let layout = Layout::new(items, settings, folds, None);
    let was_open: HashSet<&ItemId> = open.iter().flatten().collect();
    let turns = layout
        .blocks
        .iter()
        .filter(|block| block.level == Level::Turn);
    let again = turns.filter_map(|block| {
        let inside = layout.inside(block, items);
        let is_it = inside.iter().any(|item| was_open.contains(item));
        is_it.then(|| {
            let item = items[block.at].id.clone();
            let level = Level::Turn;
            (BlockId { level, item }, inside)
        })
    });
    let again = again.collect();
    folds.keep_open(again);
}

/// What isn't finished yet, of what the conversation has a block for: the items, and the Turns.
pub(crate) fn unfinished(view: &ViewState<'_>) -> (HashSet<ItemId>, HashSet<TurnId>) {
    let layout = Conversation::new(view, Size::default()).layout;
    let items = layout.unfinished.into_iter().cloned().collect();
    let turns = layout.unfinished_turns.into_iter().cloned().collect();
    (items, turns)
}

/// Something that changes on the screen with time alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Moving {
    /// Text that shows bit by bit.
    Text,
    /// Work that goes on, or whose output is about to go.
    Work,
}

/// What moves in the conversation in an area of this size. Text comes first, since it is faster.
pub(crate) fn moving(view: &ViewState<'_>, size: Size) -> Option<Moving> {
    let conversation = Conversation::new(view, size);
    let end = view.scroll.saturating_add(size.height.into());
    let mut below = conversation.footer().len();
    let mut works = false;
    for (at, block) in conversation.layout.blocks.iter().enumerate().rev() {
        if below >= end {
            break;
        }
        let (blank, rows) = conversation.block(at, Colors::Off);
        // Where nothing of a text shows yet, its first row is still to come.
        let is_on_screen = rows.is_empty() || below + rows.len() > view.scroll;
        below += blank.len() + rows.len();
        if !is_on_screen || block.level != Level::Item {
            continue;
        }
        let item = &conversation.items[block.at];
        let (is_behind, moves) = match block.kind {
            // Only its label shows.
            BlockKind::Thought {
                live: false,
                open: false,
            } => (false, false),
            BlockKind::Plain | BlockKind::Thought { .. } => {
                (view.pace.is_behind(&item.id), view.pace.moves(&item.id))
            }
            BlockKind::Subagent { .. } => (false, !is_done(item)),
            BlockKind::Call { live, .. } => {
                let lingers = view.folds.lingering.contains_key(&item.id);
                (false, live && lingers && !view.folds.is_held(&item.id))
            }
            BlockKind::Calls { .. } | BlockKind::Worked { .. } | BlockKind::SteadMessage { .. } => {
                (false, false)
            }
        };
        if is_behind {
            return Some(Moving::Text);
        }
        works |= moves;
    }
    works.then_some(Moving::Work)
}

/// How a thought shows.
#[derive(Clone, Copy)]
struct ThoughtView {
    /// Whether the agent has it, or it is held as if it did.
    live: bool,
    open: bool,
    /// Whether all of its text shows, with none of it still to come.
    all: bool,
}

/// Rows under the last block of the log, which are one more block if they have an id.
struct Below {
    id: Option<BlockId>,
    blank: Vec<Row>,
    rows: Vec<Row>,
}

/// What the blocks are drawn from.
struct Conversation<'a> {
    view: &'a ViewState<'a>,
    items: &'a [Item],
    layout: Layout<'a>,
    /// The plan that waits for the user.
    plan: Option<&'a ItemId>,
    width: usize,
    height: u16,
}

impl<'a> Conversation<'a> {
    fn new(view: &'a ViewState<'a>, size: Size) -> Self {
        let items = view.items.as_slice();
        let plan = view.proposed_plan();
        let settings = &view.loaded.config.conversation;
        let layout = match view.open_subagent() {
            Some(subagent) => Layout::of_subagent(items, settings, view.folds, subagent.id),
            None => Layout::new(items, settings, view.folds, plan),
        };
        Self {
            view,
            items,
            layout,
            plan,
            width: size.width.into(),
            height: size.height,
        }
    }

    /// What shows under the last block, from the top: what the agent is doing, and then the
    /// cards of the Thread's pull requests. The one that the header's badge names shows whole, and
    /// any other in a line, so that they leave room for the conversation.
    fn below(&self) -> Vec<Below> {
        let mut below = vec![Below {
            id: None,
            blank: Vec::new(),
            rows: self.footer(),
        }];
        let thread = self.view.open_thread().filter(|_| {
            self.view.open_subagent().is_none() && self.view.status != ThreadStatus::Opening
        });
        let Some(thread) = thread else {
            return below;
        };
        let cards = self.view.index.pull_requests(thread);
        let badge = self.view.index.badge_card(thread);
        for (at, card) in cards.iter().enumerate() {
            let is_whole = badge.map_or(at == 0, |badge| badge == card);
            let follows_line = at > 0 && !is_whole && badge != cards.get(at - 1);
            below.push(Below {
                id: Some(BlockId {
                    level: Level::PullRequest,
                    item: ItemId::new(card.url.as_str()),
                }),
                // Lines go together.
                blank: if follows_line {
                    Vec::new()
                } else {
                    vec![Row::default()]
                },
                rows: if is_whole {
                    cards::pull_request(card, self.width)
                } else {
                    vec![cards::pull_request_line(card, self.width)]
                },
            });
        }
        below
    }

    /// The rows below the last block while the Thread's Turn runs: what the agent does, and for how
    /// long.
    fn footer(&self) -> Vec<Row> {
        let settings = &self.view.loaded.config.conversation;
        let label = match self.view.status {
            _ if self.view.open_subagent().is_some() => return Vec::new(),
            ThreadStatus::Opening | ThreadStatus::Idle => return Vec::new(),
            ThreadStatus::Interrupting => "Interrupting",
            // Nothing else says that it does more.
            ThreadStatus::Working if settings.tools == ToolCalls::Hide => "Thinking",
            ThreadStatus::Working => "Working",
        };
        let pulse = self.view.pulse();
        let start = running_turn(self.items, self.view.has_older).map(|at| &self.items[at]);
        let start = start.filter(|it| matches!(it.kind, ItemKind::TurnStarted { .. }));
        let time = between(start.and_then(created), self.now()).map(duration);
        let time = time.map(|time| format!(" · {time}").dim());
        let row = time.into_iter().fold(pulse.shimmer_text(label), Row::then);
        let row = row.after(gutter_of(pulse.spinner().yellow()));
        let blank = (!self.layout.blocks.is_empty()).then(Row::default);
        blank.into_iter().chain([row]).collect()
    }

    fn now(&self) -> Option<i64> {
        self.view.now.map(|now| now.unix_millis())
    }

    /// What shows of an item's text, and whether there is more to come. With `all`, it is all
    /// that there is.
    fn so_far<'t>(&self, item: &Item, text: &'t str, all: bool) -> (&'t str, bool) {
        if all {
            return (text, false);
        }
        self.view.pace.so_far(&item.id, text)
    }

    /// Where the block with this id is.
    fn find(&self, id: &BlockId) -> Option<usize> {
        let is_it = |block: &Block| block.level == id.level && self.items[block.at].id == id.item;
        // It is nearly always among the last.
        self.layout.blocks.iter().rposition(is_it)
    }

    fn id(&self, level: Level, at: usize) -> BlockId {
        let item = self.items[at].id.clone();
        BlockId { level, item }
    }

    /// The `height` rows above the last `scroll` ones, and how many rows it went through for them.
    fn window(&self, scroll: usize, height: usize) -> (Vec<Shown>, usize) {
        let end = scroll.saturating_add(height);
        let mut blocks = Vec::new();
        let mut count = 0;
        for under in self.below().into_iter().rev() {
            if count >= end {
                break;
            }
            let below = count;
            count += under.blank.len() + under.rows.len();
            if count > scroll {
                let blank = under.blank.into_iter();
                let blank = blank.map(|row| Shown { row, block: None });
                let id = under.id;
                let rows = under.rows.into_iter().map(|row| Shown {
                    row,
                    block: id.clone(),
                });
                let mut shown: Vec<Shown> = blank.chain(rows).collect();
                shown.truncate(count - scroll.max(below));
                blocks.push(shown);
            }
        }
        for at in (0..self.layout.blocks.len()).rev() {
            if count >= end {
                break;
            }
            let below = count;
            // What is wholly below what shows only counts, so it needs no colours.
            let shows = below >= scroll;
            let colors = if shows { Colors::On } else { Colors::Off };
            let (mut blank, mut rows) = self.block(at, colors);
            count += blank.len() + rows.len();
            if count > scroll {
                if !shows {
                    (blank, rows) = self.block(at, Colors::On);
                }
                let block = &self.layout.blocks[at];
                let id = self.id(block.level, block.at);
                self.highlight(block, &id, &mut rows);
                let blank = blank.into_iter().map(|row| Shown { row, block: None });
                let rows = rows.into_iter().map(|row| Shown {
                    row,
                    block: Some(id.clone()),
                });
                let mut shown: Vec<Shown> = blank.chain(rows).collect();
                shown.truncate(count - scroll.max(below));
                blocks.push(shown);
            }
        }
        let mut rows: Vec<Shown> = blocks.into_iter().rev().flatten().collect();
        rows.drain(..rows.len().saturating_sub(height));
        (rows, count)
    }

    /// Marks what find looks for in the rows of a block of one item.
    fn highlight(&self, block: &Block, id: &BlockId, rows: &mut [Row]) {
        let Some(find) = self.view.find.filter(|find| !find.query.is_empty()) else {
            return;
        };
        if block.level != Level::Item || !is_searched(&self.items[block.at]) {
            return;
        }
        let current = find.current.as_ref().filter(|(block, _)| block == id);
        let mut found: Vec<Vec<(Range<usize>, Style)>> = vec![Vec::new(); rows.len()];
        for (nth, parts) in matches_in(rows, &find.query).into_iter().enumerate() {
            let is_current = current.is_some_and(|(_, current)| *current == nth);
            let style = match_style(is_current);
            for (row, bytes) in parts {
                found[row].push((bytes, style));
            }
        }
        for (row, found) in rows.iter_mut().zip(found) {
            row.highlight(&found);
        }
    }

    /// The rows of `item` with all that it says, as they are when find has gone to it, whatever
    /// folds or hides it now.
    fn all_of(&self, item: &Item) -> Vec<Row> {
        let width = match origin_name(item.origin) {
            Some(_) => self.width.saturating_sub(origin_bar().width()),
            None => self.width,
        };
        let text_width = width.saturating_sub(GUTTER.into());
        const WHOLE: ThoughtView = ThoughtView {
            live: false,
            open: true,
            all: true,
        };
        match &item.kind {
            ItemKind::Reasoning { .. } => {
                let at = self.items.iter().rposition(|it| it.id == item.id);
                at.map_or_else(Vec::new, |at| self.thought(at, WHOLE, text_width))
            }
            ItemKind::ToolCall {
                output,
                attachments,
                status,
                ..
            } => {
                let call = Call::of(item);
                call.map_or_else(Vec::new, |call| {
                    let detail = Detail::Open(usize::MAX);
                    let still = self.view.pulse().still();
                    tool_call(
                        call,
                        output,
                        attachments,
                        *status,
                        detail,
                        still,
                        text_width,
                    )
                })
            }
            ItemKind::SubagentStarted { .. } => {
                let subagent = Subagent::new(item, self.items, &self.layout, None, None);
                subagent
                    .map(|subagent| subagent.row(self.view.pulse(), width))
                    .into_iter()
                    .collect()
            }
            _ => self.item(item, Colors::Off, width, true),
        }
    }

    /// The rows of the block at `at`, with the marks of where it came from and what became of it,
    /// after the blank ones that set it apart from the block before it.
    fn block(&self, at: usize, colors: Colors) -> (Vec<Row>, Vec<Row>) {
        let block = &self.layout.blocks[at];
        let item = &self.items[block.at];
        let bar = origin_bar();
        let origin = origin_name(item.origin);
        let width = match origin {
            Some(_) => self.width.saturating_sub(bar.width()),
            None => self.width,
        };
        // However deep it is, half of the width is for what it says.
        let indent = (block.depth * INDENT).min(width / 2);
        let mut rows = self.rows(block, colors, width - indent);
        if rows.is_empty() {
            return (Vec::new(), rows);
        }
        // What has no frame of its own is after the gutter.
        let after_gutter = |row: Row| {
            let end = row.line.width().max(usize::from(GUTTER) + 1);
            row.framed_at(GUTTER.into()..end)
        };
        rows = rows.into_iter().map(after_gutter).collect();
        let is_rewound = match &block.kind {
            BlockKind::Worked { work, .. } => work.is_rewound,
            _ => item.rewound_by.is_some(),
        };
        if is_rewound {
            rows = rows.into_iter().map(left_behind).collect();
        }
        // What is folded opens wherever it is clicked. Once it is open, only its first row folds it.
        let clickable = match block.open() {
            None => 0,
            Some(false) => rows.len(),
            Some(true) => 1,
        };
        for row in rows.iter_mut().take(clickable) {
            let hit = Hit::OpenOrFold(self.id(block.level, block.at));
            // The space after the text too.
            row.clicks = vec![(0..width - indent, hit)];
        }
        if indent > 0 {
            let indented = |row: Row| row.after(" ".repeat(indent).into());
            rows = rows.into_iter().map(indented).collect();
        }
        let previous = at.checked_sub(1).map(|at| &self.layout.blocks[at]);
        let goes_on = previous.is_some_and(|it| self.items[it.at].origin == item.origin);
        let is_apart = previous.is_some_and(|it| !(self.is_compact(it) && self.is_compact(block)));
        let mut blank = Vec::new();
        if let Some(origin) = origin {
            if goes_on && is_apart {
                blank.push(Row::from(Line::default()).framed().after(bar.clone()));
            }
            if !goes_on {
                rows.insert(
                    0,
                    cut(origin, Style::new().magenta(), width).label().framed(),
                );
            }
            rows = rows.into_iter().map(|row| row.after(bar.clone())).collect();
        } else if goes_on && is_apart {
            blank.push(Row::default());
        }
        if previous.is_some() && !goes_on {
            blank.push(Row::default());
        }
        (blank, rows)
    }

    fn rows(&self, block: &Block, colors: Colors, width: usize) -> Vec<Row> {
        let item = &self.items[block.at];
        let settings = &self.view.loaded.config.conversation;
        let text_width = width.saturating_sub(GUTTER.into());
        let in_gutter = |rows| marked(gutter(""), rows);
        let pulse = self.view.pulse();
        // Find went to it, or the user reads back.
        let found = self.view.folds.found.contains(&item.id);
        let all = found || self.view.folds.is_held(&item.id);
        match &block.kind {
            BlockKind::Plain => self.item(item, colors, width, all),
            BlockKind::Thought { live, open } => {
                let (live, open) = (*live, *open);
                in_gutter(self.thought(block.at, ThoughtView { live, open, all }, text_width))
            }
            BlockKind::Calls { counted, open, .. } => {
                let failed = counted.iter().filter(|at| has_failed(&self.items[**at]));
                let failed = failed.count();
                let calls = counted.iter().filter_map(|at| Call::of(&self.items[*at]));
                let summary = summary_of(&calls.collect::<Vec<_>>());
                let ends = failures(failed).into_iter().chain([mark(*open)]);
                in_gutter(vec![folded(&summary, ends.collect(), text_width)])
            }
            BlockKind::Call { live, open } => {
                let (
                    Some(call),
                    ItemKind::ToolCall {
                        output,
                        attachments,
                        status,
                        ..
                    },
                ) = (Call::of(item), &item.kind)
                else {
                    return Vec::new();
                };
                let lines = usize::from(settings.output_lines);
                let shows_output = settings.output == CommandOutput::Inline;
                let detail = if *open && found {
                    Detail::Open(usize::MAX)
                } else if *open {
                    Detail::Open(lines)
                } else if *live && call.tool_kind == ToolKind::Command && shows_output {
                    Detail::Output(live_lines(lines, self.height))
                } else {
                    Detail::Row
                };
                // One that the Harness never ended doesn't run on after its Turn.
                let pulse = if *live { pulse } else { pulse.still() };
                tool_call(
                    call,
                    output,
                    attachments,
                    *status,
                    detail,
                    pulse,
                    text_width,
                )
            }
            BlockKind::SteadMessage { open } => {
                let ItemKind::UserMessage { text, sender, .. } = &item.kind else {
                    return Vec::new();
                };
                let open = *open || found;
                stead::message(sender.as_ref(), text, open, text_width)
                    .into_iter()
                    .map(|row| row.after(gutter("")))
                    .collect()
            }
            BlockKind::Subagent { boxed, peek, .. } => {
                let ended = self.view.folds.ended.get(&item.id).copied();
                let now = self.view.now;
                let subagent = Subagent::new(item, self.items, &self.layout, ended, now);
                let mut rows = subagent.map_or_else(Vec::new, |subagent| {
                    if *boxed {
                        subagent.card(pulse, width)
                    } else {
                        vec![subagent.row(pulse, width)]
                    }
                });
                if *peek {
                    let did = peek_at(item, self.items, &self.layout, settings, pulse, text_width);
                    rows.extend(in_gutter(did));
                }
                rows
            }
            BlockKind::Worked { work, open, .. } => {
                let mut text = "Worked".to_owned();
                if let Some(time) = work.time {
                    text = format!("Worked for {}", duration(time));
                }
                if work.subagents > 0 {
                    text = format!("{text} · {}", counted(work.subagents, "Subagent"));
                }
                let in_all = work.in_all.map(duration);
                let in_all = in_all.map(|time| format!(" · {time} in all").dim());
                let ends = failures(work.failed).into_iter().chain(in_all);
                let ends = ends.chain(open.map(mark)).collect();
                in_gutter(vec![folded(&text, ends, text_width)])
            }
        }
    }

    /// A thought: how long it took, and its text or, while it is live, the last lines of it.
    fn thought(&self, at: usize, view: ThoughtView, width: usize) -> Vec<Row> {
        let ThoughtView { live, open, all } = view;
        let item = &self.items[at];
        let ItemKind::Reasoning { text } = &item.kind else {
            return Vec::new();
        };
        let end = thought_end(self.items, at);
        let now = self.now().filter(|_| live);
        let time = between(created(item), end.map_or(now, created));
        let time = time.filter(|time| *time >= 1000).map(duration);
        let label = if live && end.is_none() {
            let time = time.map(|time| format!(" · {time}").dim());
            let label = self.view.pulse().shimmer_text("Thinking");
            time.into_iter().chain([mark(open)]).fold(label, Row::then)
        } else {
            let text = time.map_or("Thought".to_owned(), |time| format!("Thought for {time}"));
            folded(&text, vec![mark(open)], width)
        };
        let mut rows = vec![label];
        if open || live {
            let indent = Span::raw(" ".repeat(INDENT));
            let room = width.saturating_sub(INDENT).max(1);
            let (text, _) = self.so_far(item, text, all);
            let mut text = plain(text.trim(), Style::new().dim().italic(), room);
            if !open {
                text.retain(|row| row.line.width() > 0);
                text.drain(..text.len().saturating_sub(LIVE_THOUGHT_LINES));
            }
            rows.extend(text.into_iter().map(|row| row.after(indent.clone())));
        }
        rows
    }

    /// Whether a block needs no space between it and another such block.
    fn is_compact(&self, block: &Block) -> bool {
        match &block.kind {
            BlockKind::Plain => matches!(
                self.items[block.at].kind,
                ItemKind::ThreadLink { .. }
                    | ItemKind::TurnDiff { .. }
                    | ItemKind::Notice { .. }
                    | ItemKind::Unknown { .. }
            ),
            BlockKind::Subagent { boxed, .. } => !boxed,
            BlockKind::Worked { open, .. } => open.is_some(),
            // It stands apart, as a message does.
            BlockKind::SteadMessage { .. } => false,
            BlockKind::Thought { .. } | BlockKind::Calls { .. } | BlockKind::Call { .. } => true,
        }
    }

    /// The rows of an item that doesn't fold.
    /// With `all`, what was asked shows although it has been answered.
    fn item(&self, item: &Item, colors: Colors, width: usize, all: bool) -> Vec<Row> {
        let text_width = width.saturating_sub(GUTTER.into());
        let in_gutter = |mark: Span<'static>, rows| marked(gutter_of(mark), rows);
        let dim = Style::new().dim();
        match &item.kind {
            // One with a block of its own says what started the Turn instead of a message.
            ItemKind::TurnStarted { cause } if has_other_cause(item) => {
                in_gutter("↻".dim(), stead::turn_cause(cause, text_width))
            }
            // The statusline has the place for the context window, and the others have blocks of
            // their own.
            ItemKind::TurnStarted { .. }
            | ItemKind::ContextUsage { .. }
            | ItemKind::Reasoning { .. }
            | ItemKind::ToolCall { .. }
            | ItemKind::SubagentStarted { .. } => Vec::new(),
            ItemKind::TurnFinished { outcome } => {
                let color = match outcome {
                    TurnOutcome::Completed => Color::Reset,
                    TurnOutcome::Failed => Color::Red,
                    TurnOutcome::Interrupted { .. } => Color::Yellow,
                };
                let label = format!("Turn {}", outcome_name(*outcome));
                vec![divider(&label, color, width)]
            }
            ItemKind::UserMessage {
                text, attachments, ..
            } => cards::bubble(
                text,
                attachments,
                self.view.known_chips,
                &self.view.loaded.config.chips,
                width,
            ),
            ItemKind::AssistantMessage { text } => {
                let (text, grows) = self.so_far(item, text, all);
                let lookup = |dest: &str| {
                    self.view
                        .local_image(dest)
                        .cloned()
                        .unwrap_or(LocalImage::Missing)
                };
                let rows =
                    markdown::render_with_images(text, grows, colors, text_width, Some(&lookup));
                in_gutter("".into(), rows)
            }
            ItemKind::ApprovalRequest {
                reason,
                options,
                can_always_allow,
                ..
            } => {
                let resolution = item.resolution.as_ref();
                let approval = |call| {
                    cards::approval(
                        cards::ApprovalCard {
                            item_id: &item.id,
                            call,
                            reason: reason.as_deref(),
                            options,
                            can_always_allow: *can_always_allow,
                            is_open: self.view.is_open_approval(item),
                            keys: approval_keys(self.view),
                            resolution,
                            held: all,
                        },
                        width,
                    )
                };
                Call::of(item).map_or_else(Vec::new, approval)
            }
            ItemKind::Question { prompts, .. } => {
                let resolution = item.resolution.as_ref();
                let by = resolution.and_then(|resolution| resolution.thread_id.as_ref());
                let by = by.map(|id| self.thread_name(id));
                cards::question(prompts, resolution, by.as_deref(), all, width)
            }
            ItemKind::Plan { text } => {
                let is_open = self.plan == Some(&item.id);
                let key = is_open.then(|| {
                    let keymap = &self.view.loaded.keymap;
                    let key = keymap.key_for(Context::Conversation, Action::ImplementPlan);
                    key.unwrap_or_default()
                });
                let (text, grows) = self.so_far(item, text, all);
                cards::plan(text, grows, colors, key.as_deref(), width)
            }
            ItemKind::TodoList { todos } => cards::todo_list(todos, width),
            ItemKind::TurnDiff { .. } => {
                let text = "Changes of this Turn";
                let hit = Hit::TurnDiff(item.turn_id.clone());
                let row = cut(text, LINK, text_width).on_click(Some(hit));
                vec![row.after(gutter_of("±".cyan()))]
            }
            ItemKind::Handoff { reason, .. } => {
                let label = match reason {
                    HandoffReason::ProfileSwitch => "Handoff to the new Harness profile",
                    HandoffReason::Fork => "Handoff for the Fork",
                    HandoffReason::Rewind => "Handoff for the Rewind",
                    HandoffReason::Recovery => "Handoff, since the Harness session was lost",
                };
                vec![divider(label, Color::Blue, width)]
            }
            ItemKind::Rewind { .. } => {
                let label = "Rewind: what is struck through was left behind";
                vec![divider(label, Color::Yellow, width)]
            }
            ItemKind::FreshSession => {
                let label = "Fresh session: the agent knows nothing from before";
                vec![divider(label, Color::Yellow, width)]
            }
            ItemKind::ProfileChanged {
                from_profile,
                to_profile,
                switch,
            } => {
                let how = match switch {
                    ProfileSwitch::Native => "",
                    ProfileSwitch::Handoff => ", with a Handoff",
                };
                let label = format!("Harness profile: {from_profile} → {to_profile}{how}");
                vec![divider(&label, Color::Blue, width)]
            }
            ItemKind::ExternalCatchUp => {
                let label = "Another program wrote to the Harness session";
                vec![divider(label, Color::Magenta, width)]
            }
            ItemKind::ForkOrigin {
                parent_thread_id, ..
            } => vec![self.thread_link("⇠", "Forked from ", parent_thread_id, text_width)],
            ItemKind::ThreadLink {
                thread_id,
                relation: ThreadRelation::Delegated,
            } => vec![self.thread_link("⇢", "Delegated to ", thread_id, text_width)],
            ItemKind::Notice { level, text } => notice(*level, text, width),
            ItemKind::Unknown { name, .. } => {
                let text = format!("Unknown item: {name}");
                vec![cut(&text, dim, text_width).after(gutter_of("?".dim()))]
            }
        }
    }

    /// A link to another Thread, which opens it as long as there is one.
    fn thread_link(&self, mark: &str, what: &'static str, id: &ThreadId, width: usize) -> Row {
        let is_there = self.view.index.thread(id).is_some();
        let style = if is_there { LINK } else { Style::new() };
        let what = what.dim();
        let room = width.saturating_sub(what.width());
        cut(&self.thread_name(id), style, room)
            .after(what)
            .on_click(is_there.then(|| Hit::Thread(id.clone())))
            .after(gutter(mark).magenta())
    }

    /// What a Thread is called.
    fn thread_name(&self, id: &ThreadId) -> String {
        let thread = self.view.index.thread(id);
        let name = thread.map(|thread| one_line(thread.name()));
        name.unwrap_or_else(|| "a Thread that isn't here".to_owned())
    }
}

/// How many lines of a command's output show at once while it runs, where the settings have `lines`
/// and the conversation is this high. Where it is low, that is about a quarter of it.
fn live_lines(lines: usize, height: u16) -> usize {
    lines.min(usize::from(height / 4).max(2))
}

/// The one line that something folds to. What is at its `ends` shows whole.
fn folded(text: &str, ends: Vec<Span<'static>>, width: usize) -> Row {
    let used: usize = ends.iter().map(Span::width).sum();
    let start = cut(text, Style::new().dim(), width.saturating_sub(used)).label();
    ends.into_iter().fold(start, Row::then)
}

/// Says whether something is open.
fn mark(open: bool) -> Span<'static> {
    if open { " ⌄" } else { " ›" }.dim()
}

/// Says how many calls failed, if any did.
fn failures(count: usize) -> Option<Span<'static>> {
    (count > 0).then(|| format!(" · {count} failed").red())
}

/// Where an item came from, if Steady didn't record it as it happened.
fn origin_name(origin: Origin) -> Option<&'static str> {
    match origin {
        Origin::Live => None,
        Origin::External => Some("External: from another program"),
        Origin::Migrated => Some("Migrated: from before Stead"),
    }
}

/// What is down the side of every row that Steady didn't record as it happened.
fn origin_bar() -> Span<'static> {
    "┆ ".magenta()
}

/// A row of an item that a Rewind left behind: its text is dimmed and struck through, and a click
/// on it does nothing.
fn left_behind(mut row: Row) -> Row {
    row.clicks.clear();
    for span in &mut row.line.spans {
        span.style = span.style.dim();
        if span.content.chars().any(char::is_alphanumeric) {
            span.style = span.style.add_modifier(Modifier::CROSSED_OUT);
        }
    }
    row
}
