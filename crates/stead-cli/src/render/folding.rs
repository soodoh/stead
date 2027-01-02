//! What the conversation shows of a Thread log: `[conversation]`'s settings and what the user has
//! opened, applied to the items. [`Layout::new`] says which blocks there are, one below the other.
//! How a block looks, and how many rows it takes, is up to the caller.

use std::collections::{HashMap, HashSet};

use stead_protocol::Timestamp;
use stead_protocol::thread_log::{
    Item, ItemId, ItemKind, ItemStatus, MessageSender, NoticeLevel, Origin, SteadReasonKind,
    SubagentId, TurnId, TurnOutcome,
};

use crate::config::{
    CommandOutput, Conversation as Settings, FinishedTurns, Messages, Subagents, Thinking,
    ToolCalls,
};
use crate::text::created_at;

/// Which of the blocks that start with the same item is meant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Level {
    /// The work of a finished Turn, between two messages of the user's.
    Turn,
    /// A run of tool calls.
    Calls,
    /// The item itself.
    Item,
    /// The card of a pull request, under the items. Its "item" is the pull request's address.
    PullRequest,
}

/// What a block is known by, which stays the same as the log grows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BlockId {
    pub(crate) level: Level,
    /// The first item in it.
    pub(crate) item: ItemId,
}

/// What the user has opened and folded by hand. In a block that is folded, nothing is open.
#[derive(Debug, Default)]
struct Opened {
    /// The Turns that are open.
    turns: HashSet<ItemId>,
    /// The calls of each run that is open. One that joins another run, or stays in a part of it, has
    /// that open too.
    calls: HashSet<ItemId>,
    /// The items that were opened or folded.
    items: HashMap<ItemId, bool>,
    /// The Subagents whose last activity shows under them.
    peeked: HashSet<ItemId>,
}

impl Opened {
    /// Whether the item is open, or the run of calls that it is in, or it is peeked at.
    fn has(&self, id: &ItemId) -> bool {
        self.calls.contains(id) || self.items.get(id) == Some(&true) || self.peeked.contains(id)
    }

    fn fold_all(&mut self, items: &[ItemId]) {
        for id in items {
            self.calls.remove(id);
            self.peeked.remove(id);
            if self.items.get(id) == Some(&true) {
                self.items.remove(id);
            }
        }
    }
}

/// What a View of a Thread log shows by more than the log and the settings. The conversation's
/// lasts until the user leaves the Thread, and a Subagent View's until they leave that.
#[derive(Debug, Default)]
pub(crate) struct Folds {
    opened: Opened,
    /// While the user reads back, what was unfinished at some point since they scrolled up. It
    /// keeps the form that it had then.
    pub(crate) held: Option<HashSet<ItemId>>,
    /// The Turns that were running then, which count while `held` is there. They are known by
    /// their ids, since loading older items changes which item a Turn starts with.
    pub(crate) held_turns: HashSet<TurnId>,
    /// When each Subagent and tool call ended, as far as it was seen to.
    pub(crate) ended: HashMap<ItemId, Timestamp>,
    /// The commands that ended a moment ago, whose output still shows, and when it goes.
    pub(crate) lingering: HashMap<ItemId, Timestamp>,
    /// The block that the cursor was put on.
    pub(crate) cursor: Option<BlockId>,
    /// The item that find went to, and the Subagents it is in. No setting hides them, and all of
    /// the item shows once it is open.
    pub(crate) found: HashSet<ItemId>,
}

impl Folds {
    /// With nothing opened yet, what a View starts with that has seen this work end.
    pub(crate) fn that_saw_end(ended: HashMap<ItemId, Timestamp>) -> Self {
        Self {
            ended,
            ..Self::default()
        }
    }

    /// Opens or folds a block, which has these items `inside`. What is in it folds with it.
    pub(crate) fn set(&mut self, block: &BlockId, inside: &[ItemId], open: bool) {
        let opened = &mut self.opened;
        if !open {
            opened.fold_all(inside);
        }
        match (block.level, open) {
            (Level::Turn, true) => {
                opened.turns.insert(block.item.clone());
            }
            (Level::Turn, false) => {
                opened.turns.remove(&block.item);
            }
            (Level::Calls, true) => opened.calls.extend(inside.iter().cloned()),
            (Level::Calls, false) => {}
            (Level::Item, _) => {
                opened.items.insert(block.item.clone(), open);
            }
            // A card doesn't fold.
            (Level::PullRequest, _) => {}
        }
    }

    /// Whether the user has opened anything that is still open.
    pub(crate) fn has_open(&self) -> bool {
        let opened = &self.opened;
        let of_items = opened.items.values().any(|open| *open) || !opened.peeked.is_empty();
        of_items || !opened.turns.is_empty() || !opened.calls.is_empty()
    }

    /// Keeps the blocks open that are, whatever becomes of what they are open for.
    pub(crate) fn keep_open(&mut self, open: Vec<(BlockId, Vec<ItemId>)>) {
        for (block, inside) in open {
            self.set(&block, &inside, true);
        }
    }

    /// Shows the last activity of the Subagent under it, or with `peek` false no longer.
    pub(crate) fn set_peek(&mut self, subagent: &ItemId, peek: bool) {
        if peek {
            self.opened.peeked.insert(subagent.clone());
        } else {
            self.opened.peeked.remove(subagent);
        }
    }

    pub(crate) fn is_peeked(&self, subagent: &ItemId) -> bool {
        self.opened.peeked.contains(subagent)
    }

    pub(super) fn is_held(&self, id: &ItemId) -> bool {
        self.held.as_ref().is_some_and(|held| held.contains(id))
    }

    fn is_turn_held(&self, id: &TurnId) -> bool {
        self.held.is_some() && self.held_turns.contains(id)
    }
}

/// A block of the conversation.
#[derive(Debug)]
pub(super) struct Block {
    pub(super) level: Level,
    /// Where its first item is.
    pub(super) at: usize,
    /// How many blocks it is in.
    pub(super) depth: usize,
    /// The open blocks it is in, from the outermost.
    pub(super) around: Vec<(Level, usize)>,
    pub(super) kind: BlockKind,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum BlockKind {
    /// An item that doesn't fold.
    Plain,
    /// A thought, which is `live` while the agent has it or it is held as if it did.
    Thought { live: bool, open: bool },
    /// The line for a run of calls, and which of them it counts.
    Calls {
        run: Vec<usize>,
        counted: Vec<usize>,
        open: bool,
    },
    /// A tool call, which is `live` while it runs or shows as if it did.
    Call { live: bool, open: bool },
    /// A message from Stead, on a line that opens to its text.
    SteadMessage { open: bool },
    /// A Subagent, in a box or on a line, which may show the last of what it did under that.
    Subagent { boxed: bool, open: bool, peek: bool },
    /// How long the agent worked, and what it did, which opens unless there is nothing in it.
    Worked {
        work: Work,
        items: Vec<usize>,
        open: Option<bool>,
    },
}

impl Block {
    /// Whether it is open, if it can be.
    pub(super) fn open(&self) -> Option<bool> {
        match &self.kind {
            BlockKind::Plain => None,
            BlockKind::Thought { open, .. }
            | BlockKind::SteadMessage { open }
            | BlockKind::Calls { open, .. }
            | BlockKind::Call { open, .. }
            | BlockKind::Subagent { open, .. } => Some(*open),
            BlockKind::Worked { open, .. } => *open,
        }
    }
}

/// What the agent did in a Turn between two messages of the user's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Work {
    /// How long it took, in milliseconds.
    pub(super) time: Option<i64>,
    /// How long the whole Turn took, at the end of one that was steered.
    pub(super) in_all: Option<i64>,
    pub(super) subagents: usize,
    /// How many calls failed.
    pub(super) failed: usize,
    /// Whether a Rewind left all of it behind.
    pub(super) is_rewound: bool,
}

/// The blocks of a conversation, from its top.
#[derive(Debug)]
pub(super) struct Layout<'a> {
    pub(super) blocks: Vec<Block>,
    /// What isn't finished yet, or is held as if it weren't.
    pub(super) unfinished: Vec<&'a ItemId>,
    /// The Turns that are running, or are held as if they were.
    pub(super) unfinished_turns: Vec<&'a TurnId>,
    /// Where the items of each Subagent are.
    pub(super) scopes: HashMap<&'a SubagentId, Vec<usize>>,
}

impl<'a> Layout<'a> {
    /// `plan` is the plan that waits for the user.
    pub(super) fn new(
        items: &'a [Item],
        settings: &'a Settings,
        folds: &'a Folds,
        plan: Option<&'a ItemId>,
    ) -> Self {
        Self::build(items, settings, folds, plan, None)
    }

    /// The blocks of the Subagent's View: what it did, with all of it showing whatever the
    /// settings hide.
    pub(super) fn of_subagent(
        items: &'a [Item],
        settings: &'a Settings,
        folds: &'a Folds,
        subagent: &'a SubagentId,
    ) -> Self {
        Self::build(items, settings, folds, None, Some(subagent))
    }

    /// The blocks of the Thread's conversation, or with a `root` of that Subagent's View.
    fn build(
        items: &'a [Item],
        settings: &'a Settings,
        folds: &'a Folds,
        plan: Option<&'a ItemId>,
        root: Option<&'a SubagentId>,
    ) -> Self {
        let mut scopes: HashMap<&SubagentId, Vec<usize>> = HashMap::new();
        let mut starts: HashMap<&SubagentId, &Item> = HashMap::new();
        for item in items {
            if let ItemKind::SubagentStarted { subagent_id, .. } = &item.kind {
                scopes.entry(subagent_id).or_default();
                starts.insert(subagent_id, item);
            }
        }
        let mut opened_inside = HashSet::new();
        for item in items.iter().filter(|item| folds.opened.has(&item.id)) {
            let mut scope = item.scope.as_ref();
            while let Some(start) = scope.and_then(|scope| starts.get(scope))
                && opened_inside.insert(&start.id)
            {
                scope = start.scope.as_ref();
            }
        }
        // They have rows of their own above the composer.
        let unread: HashSet<usize> = unread_messages(items).into_iter().collect();
        // What a Subagent does shows in it, but for what always shows. If the log doesn't say that
        // it started, there is nothing to show it in.
        let mut main = Vec::new();
        for (at, item) in items.iter().enumerate() {
            if unread.contains(&at) {
                continue;
            }
            // In a Subagent's View only what it did shows, whoever in it did that.
            if root.is_some_and(|root| !is_within(item, root, &starts)) {
                continue;
            }
            let is_own = item.scope.as_ref() == root;
            let inside = item.scope.as_ref().filter(|_| !is_own);
            let inside = inside.and_then(|scope| scopes.get_mut(scope));
            match inside {
                Some(_) if always_shows(item) => main.push(at),
                Some(inside) => inside.push(at),
                None => main.push(at),
            }
        }
        let mut builder = Builder {
            items,
            settings,
            folds,
            plan,
            opened_inside,
            layout: Self {
                blocks: Vec::new(),
                unfinished: Vec::new(),
                unfinished_turns: Vec::new(),
                scopes,
            },
        };
        match root {
            None => builder.conversation(&main),
            Some(root) => {
                let start = starts.get(root);
                let all = Within {
                    all: true,
                    over: start.is_some_and(|start| is_done(start)),
                    ..Within::default()
                };
                builder.body(&main, &all);
            }
        }
        builder.layout
    }

    /// The finished Turns and the runs of calls that are open.
    pub(super) fn open_blocks(&self) -> impl Iterator<Item = &Block> {
        let holds_others = |level| matches!(level, Level::Turn | Level::Calls);
        let blocks = self.blocks.iter();
        blocks.filter(move |block| holds_others(block.level) && block.open() == Some(true))
    }

    /// The items that are in a block, however deep.
    pub(super) fn inside(&self, block: &Block, items: &[Item]) -> Vec<ItemId> {
        let mut rest = match &block.kind {
            BlockKind::Worked { items, .. } => items.clone(),
            BlockKind::Calls { run, .. } => run.clone(),
            _ => self.started_by(&items[block.at]).to_vec(),
        };
        // A log in which a Subagent started itself has an end too.
        let mut inside = HashSet::new();
        while let Some(at) = rest.pop() {
            if inside.insert(at) {
                rest.extend(self.started_by(&items[at]));
            }
        }
        let ids = inside.into_iter().map(|at| items[at].id.clone());
        ids.collect()
    }

    /// Where the items of the Subagent are that `item` started, if it did start one.
    fn started_by(&self, item: &Item) -> &[usize] {
        match &item.kind {
            ItemKind::SubagentStarted { subagent_id, .. } => {
                self.scopes.get(subagent_id).map_or(&[], Vec::as_slice)
            }
            _ => &[],
        }
    }
}

/// Whether the item is something that the Subagent did, or one that it started, however deep.
/// `starts` has the items that started them.
pub(crate) fn is_within(
    item: &Item,
    subagent: &SubagentId,
    starts: &HashMap<&SubagentId, &Item>,
) -> bool {
    let mut scope = item.scope.as_ref();
    // A log in which a Subagent started itself has an end too.
    let mut seen = HashSet::new();
    while let Some(it) = scope
        && seen.insert(it)
    {
        if it == subagent {
            return true;
        }
        scope = starts.get(it).and_then(|start| start.scope.as_ref());
    }
    false
}

/// A Turn, as the items of the conversation between its start and its end.
struct Turn<'a> {
    id: Option<&'a TurnId>,
    items: Vec<usize>,
    /// Where in `items` the user steered it.
    steers: Vec<usize>,
    /// Where the item that ended it is.
    finished: Option<usize>,
}

impl<'a> Turn<'a> {
    fn new(at: usize, item: &'a Item) -> Self {
        let mut turn = Self {
            id: item.turn_id.as_ref(),
            items: Vec::new(),
            steers: Vec::new(),
            finished: None,
        };
        turn.push(at, item);
        turn
    }

    /// Whether `item`, which comes next, is a part of the Turn.
    fn takes(&self, item: &Item) -> bool {
        let is_own = item.turn_id.as_ref() == self.id;
        match &item.kind {
            ItemKind::TurnStarted { .. } => item.scope.is_some(),
            // A message shows where it was sent, though a later Turn may have taken it.
            ItemKind::UserMessage { .. } => self.finished.is_none(),
            _ => is_own || item.turn_id.is_none() && self.finished.is_none(),
        }
    }

    fn push(&mut self, at: usize, item: &Item) {
        match &item.kind {
            ItemKind::UserMessage { .. }
                if item.scope.is_none() && item.turn_id.as_ref() == self.id =>
            {
                self.steers.push(self.items.len());
            }
            ItemKind::TurnFinished { .. } if item.scope.is_none() => {
                self.finished.get_or_insert(at);
            }
            _ => {}
        }
        self.items.push(at);
    }
}

/// Where the blocks that are added go.
#[derive(Clone, Default)]
struct Within {
    depth: usize,
    around: Vec<(Level, usize)>,
    /// Whether the user opened it, so that no setting hides anything.
    all: bool,
    /// Whether the work it is a part of is over.
    over: bool,
}

impl Within {
    /// Inside of the block at `at`, which is open or not.
    fn inside(&self, level: Level, at: usize, open: bool) -> Self {
        let mut inner = self.clone();
        inner.depth += 1;
        if open {
            inner.around.push((level, at));
        }
        inner
    }
}

struct Builder<'a> {
    items: &'a [Item],
    settings: &'a Settings,
    folds: &'a Folds,
    plan: Option<&'a ItemId>,
    /// The Subagents that something is open in.
    opened_inside: HashSet<&'a ItemId>,
    layout: Layout<'a>,
}

impl<'a> Builder<'a> {
    fn conversation(&mut self, main: &[usize]) {
        let items = self.items;
        let outside = Within {
            over: true,
            ..Within::default()
        };
        // What is in no Turn.
        let mut loose = Vec::new();
        let mut turn: Option<Turn<'_>> = None;
        for &at in main {
            let item = &items[at];
            if let Some(open) = &mut turn
                && open.takes(item)
            {
                open.push(at, item);
                continue;
            }
            if let Some(turn) = turn.take() {
                self.turn(&turn);
            }
            let starts = item.scope.is_none() && matches!(item.kind, ItemKind::TurnStarted { .. });
            // The start of a Turn may not be loaded.
            let is_in_one =
                item.turn_id.is_some() && !matches!(item.kind, ItemKind::UserMessage { .. });
            if starts || is_in_one {
                self.body(&std::mem::take(&mut loose), &outside);
                turn = Some(Turn::new(at, item));
            } else {
                loose.push(at);
            }
        }
        if let Some(turn) = turn {
            self.turn(&turn);
        }
        self.body(&loose, &outside);
    }

    fn turn(&mut self, turn: &Turn<'a>) {
        let first = turn.items[0];
        let is_held = turn.id.is_some_and(|id| self.folds.is_turn_held(id));
        if let Some(id) = turn.id
            && (turn.finished.is_none() || is_held)
        {
            self.layout.unfinished_turns.push(id);
        }
        let over = turn.finished.is_some() && !is_held;
        // Where no message started it, a line says what did.
        if has_other_cause(&self.items[first]) {
            self.push(Level::Item, first, &Within::default(), BlockKind::Plain);
        }
        // Without the item that started it, such as before the tail window, how long it took isn't
        // known.
        let is_start = matches!(self.items[first].kind, ItemKind::TurnStarted { .. });
        let started = is_start.then(|| created(&self.items[first])).flatten();
        let ended = turn.finished.and_then(|at| created(&self.items[at]));
        let mut rest = 0;
        let mut steer = None;
        for next in 0..=turn.steers.len() {
            let to = turn.steers.get(next).copied();
            let items = &turn.items[rest..to.unwrap_or(turn.items.len())];
            let to_message = to.map(|to| turn.items[to]);
            let from = steer.map_or(started, |at: usize| created(&self.items[at]));
            let until = to_message.map_or(ended, |at| created(&self.items[at]));
            let in_all = (to.is_none() && steer.is_some()).then(|| between(started, ended));
            let stretch = Stretch {
                key: steer.unwrap_or(first),
                items,
                // A message ends the reply before it, whether or not the Turn is still running.
                has_reply: turn.finished.is_some() || to.is_some(),
                is_last: to.is_none(),
                time: between(from, until),
                in_all: in_all.flatten(),
            };
            self.stretch(&stretch, over);
            if let Some(message) = to_message {
                self.message(message, &Within::default());
                rest = to.map_or(rest, |to| to + 1);
            }
            steer = to_message;
        }
    }

    /// Adds what the agent did between two messages of the user's.
    fn stretch(&mut self, stretch: &Stretch<'_>, over: bool) {
        let items = stretch.items;
        let reply = stretch.has_reply.then(|| self.reply(items)).flatten();
        let within = Within {
            over,
            ..Within::default()
        };
        let mut work = Work {
            time: stretch.time,
            in_all: stretch.in_all,
            ..Work::default()
        };
        if over {
            self.count(items, &mut work);
        }
        if !over || self.settings.finished != FinishedTurns::Fold {
            let shown = items.iter().copied().filter(|at| {
                let is_message = matches!(self.items[*at].kind, ItemKind::AssistantMessage { .. });
                let is_found = self.folds.found.contains(&self.items[*at].id);
                let is_hidden = self.settings.messages == Messages::Hide && is_message;
                !is_hidden || reply == Some(*at) || is_found
            });
            let before = self.layout.blocks.len();
            self.body(&shown.collect::<Vec<_>>(), &within);
            if over && (stretch.is_last || self.layout.blocks.len() > before) {
                let worked = BlockKind::Worked {
                    work,
                    items: items.to_vec(),
                    open: None,
                };
                self.push(Level::Turn, stretch.key, &within, worked);
            }
            return;
        }

        let all = Within {
            all: true,
            ..within.clone()
        };
        let reply_at = items.iter().position(|at| Some(*at) == reply);
        let folds = |at: usize| reply != Some(at) && !self.stays(at) && self.is_visible(at, &all);
        let folded: Vec<usize> = items.iter().copied().filter(|at| folds(*at)).collect();
        let open = (!folded.is_empty()).then(|| {
            let is_open = |at: &usize| self.was_opened(*at);
            let key = &self.items[stretch.key].id;
            self.folds.opened.turns.contains(key) || folded.iter().any(is_open)
        });
        if open.is_some() || stretch.in_all.is_some() {
            let worked = BlockKind::Worked {
                work,
                items: items.to_vec(),
                open,
            };
            self.push(Level::Turn, stretch.key, &within, worked);
        }
        // What stays in place when the rest is folded comes after it once that is open, unless it
        // is a part of what the agent did before its reply.
        let is_open = open == Some(true);
        let is_outside = |(place, at): (usize, usize)| {
            let is_end = matches!(self.items[at].kind, ItemKind::TurnFinished { .. });
            let is_after = reply_at.is_some_and(|reply| place > reply);
            let stays = self.stays(at) && (!is_open || is_end || is_after);
            reply == Some(at) || stays
        };
        let places = items.iter().copied().enumerate();
        let (outside, inside): (Vec<_>, Vec<_>) = places.partition(|it| is_outside(*it));
        let only_items = |places: Vec<(usize, usize)>| -> Vec<usize> {
            places.into_iter().map(|(_, at)| at).collect()
        };
        if is_open {
            let inner = all.inside(Level::Turn, stretch.key, true);
            self.body(&only_items(inside), &inner);
        }
        self.body(&only_items(outside), &within);
    }

    /// The reply that `items` end with: the last message or plan, unless the agent went on after
    /// it.
    fn reply(&self, items: &[usize]) -> Option<usize> {
        for &at in items.iter().rev() {
            let item = &self.items[at];
            match &item.kind {
                _ if item.scope.is_some() || !shows(item) => {}
                ItemKind::AssistantMessage { .. } | ItemKind::Plan { .. } => return Some(at),
                ItemKind::ToolCall { .. }
                | ItemKind::Reasoning { .. }
                | ItemKind::SubagentStarted { .. } => return None,
                _ => {}
            }
        }
        None
    }

    fn count(&self, items: &[usize], work: &mut Work) {
        let mut shown = 0;
        let mut rewound = 0;
        for &at in items {
            let item = &self.items[at];
            shown += usize::from(shows(item));
            rewound += usize::from(shows(item) && item.rewound_by.is_some());
            match &item.kind {
                ItemKind::SubagentStarted { .. } => work.subagents += 1,
                ItemKind::ToolCall { .. } if has_failed(item) => work.failed += 1,
                _ => {}
            }
        }
        if self.settings.tools == ToolCalls::Hide {
            work.failed = 0;
        }
        if self.settings.subagents == Subagents::Hide {
            work.subagents = 0;
        }
        work.is_rewound = shown > 0 && rewound == shown;
    }

    /// Whether an item shows although the work around it is folded.
    fn stays(&self, at: usize) -> bool {
        let item = &self.items[at];
        let is_message = matches!(item.kind, ItemKind::UserMessage { .. });
        let is_end = matches!(item.kind, ItemKind::TurnFinished { .. });
        shows(item) && (always_shows(item) || is_message || is_end || self.is_proposed(at))
    }

    /// Whether an item is a plan that waits for the user, or is held as if it did.
    fn is_proposed(&self, at: usize) -> bool {
        let id = &self.items[at].id;
        let is_plan = matches!(self.items[at].kind, ItemKind::Plan { .. });
        self.plan == Some(id) || is_plan && self.folds.is_held(id)
    }

    /// Whether an item shows at all where it is.
    fn is_visible(&self, at: usize, within: &Within) -> bool {
        let item = &self.items[at];
        let settings = self.settings;
        let by_setting = match &item.kind {
            ItemKind::Reasoning { .. } => settings.thinking != Thinking::Hide,
            ItemKind::SubagentStarted { .. } => settings.subagents != Subagents::Hide,
            ItemKind::ToolCall { .. } => match settings.tools {
                ToolCalls::Group | ToolCalls::List => true,
                ToolCalls::Failed => has_failed(item) || self.is_running(at, within),
                ToolCalls::Hide => false,
            },
            _ => true,
        };
        shows(item) && (within.all || by_setting || self.folds.found.contains(&item.id))
    }

    /// Whether a call is running, or shows as if it were: it is held, or its output lingers.
    fn is_running(&self, at: usize, within: &Within) -> bool {
        let item = &self.items[at];
        let lingers = self.settings.output == CommandOutput::Inline
            && self.folds.lingering.contains_key(&item.id);
        !within.over && (!is_done(item) || lingers) || self.folds.is_held(&item.id)
    }

    /// Whether the user opened the item, the run of calls it was in, or something that is in it.
    fn was_opened(&self, at: usize) -> bool {
        let id = &self.items[at].id;
        self.folds.opened.has(id) || self.opened_inside.contains(id)
    }

    fn is_open(&self, at: usize, by_default: bool) -> bool {
        let chosen = self.folds.opened.items.get(&self.items[at].id);
        chosen.copied().unwrap_or(by_default)
    }

    fn push(&mut self, level: Level, at: usize, within: &Within, kind: BlockKind) {
        self.layout.blocks.push(Block {
            level,
            at,
            depth: within.depth,
            around: within.around.clone(),
            kind,
        });
    }

    /// Adds items one after the other, with the calls that nothing visible is between as one run.
    fn body(&mut self, items: &[usize], within: &Within) {
        let visible = items.iter().copied();
        let visible: Vec<usize> = visible.filter(|at| self.is_visible(*at, within)).collect();
        let source = |at: usize| (self.items[at].origin, &self.items[at].rewound_by);
        let is_call = |at: usize| matches!(self.items[at].kind, ItemKind::ToolCall { .. });
        let runs = visible.chunk_by(|a, b| is_call(*a) && is_call(*b) && source(*a) == source(*b));
        for run in runs {
            let at = run[0];
            let item = &self.items[at];
            match &item.kind {
                ItemKind::ToolCall { .. } => self.calls(run, within),
                ItemKind::Reasoning { .. } => self.thought(at, within),
                ItemKind::UserMessage { .. } => self.message(at, within),
                ItemKind::SubagentStarted { subagent_id, .. } => {
                    self.subagent(at, subagent_id, within, false);
                }
                _ => {
                    let waits = is_request(item) && item.resolution.is_none();
                    if waits || self.is_proposed(at) {
                        self.layout.unfinished.push(&self.items[at].id);
                    }
                    self.push(Level::Item, at, within, BlockKind::Plain);
                }
            }
        }
    }

    /// Adds a message: the user's as it is, and Stead's on a line that opens.
    fn message(&mut self, at: usize, within: &Within) {
        let kind = match &self.items[at].kind {
            ItemKind::UserMessage {
                sender: Some(_), ..
            } => BlockKind::SteadMessage {
                open: self.is_open(at, false),
            },
            _ => BlockKind::Plain,
        };
        self.push(Level::Item, at, within, kind);
    }

    fn thought(&mut self, at: usize, within: &Within) {
        let item = &self.items[at];
        let is_live = !within.over && thought_end(self.items, at).is_none();
        let live = is_live || self.folds.is_held(&item.id);
        if live {
            self.layout.unfinished.push(&item.id);
        }
        let shown = self.settings.thinking == Thinking::Show;
        let open = self.is_open(at, shown);
        self.push(Level::Item, at, within, BlockKind::Thought { live, open });
    }

    fn calls(&mut self, run: &[usize], within: &Within) {
        let first = run[0];
        let grouped = match self.settings.tools {
            ToolCalls::Group => true,
            ToolCalls::List => {
                within.depth == 0
                    && within.over
                    && self.settings.finished == FinishedTurns::KeepMessages
            }
            // Where they show only because the user opened what they are in.
            ToolCalls::Failed | ToolCalls::Hide => within.all,
        };
        if !grouped {
            for &at in run {
                self.call(at, within);
            }
            return;
        }
        let is_running = |at: &usize| self.is_running(*at, within);
        let (running, past): (Vec<usize>, Vec<usize>) = run.iter().partition(|at| is_running(at));
        if past.is_empty() {
            for at in running {
                self.call(at, within);
            }
            return;
        }
        // One that failed keeps its own line, so the run needn't be open for it.
        let failed = |at: &usize| has_failed(&self.items[*at]);
        let was_in_open = |at: &usize| self.folds.opened.calls.contains(&self.items[*at].id);
        let hides_open = |at: &usize| !failed(at) && self.is_open(*at, false);
        let open = run.iter().any(was_in_open) || past.iter().any(hides_open);
        let own_lines: Vec<usize> = past.iter().copied().filter(failed).chain(running).collect();
        let kind = BlockKind::Calls {
            run: run.to_vec(),
            counted: past,
            open,
        };
        self.push(Level::Calls, first, within, kind);
        if open {
            let inner = within.inside(Level::Calls, first, true);
            for &at in run {
                self.call(at, &inner);
            }
        } else {
            for at in own_lines {
                self.call(at, within);
            }
        }
    }

    fn call(&mut self, at: usize, within: &Within) {
        let live = self.is_running(at, within);
        if live {
            self.layout.unfinished.push(&self.items[at].id);
        }
        let open = self.is_open(at, false);
        self.push(Level::Item, at, within, BlockKind::Call { live, open });
    }

    /// Adds a Subagent with the ones it started, or once it is open with all that it does.
    fn subagent(&mut self, at: usize, id: &'a SubagentId, within: &Within, is_nested: bool) {
        let item = &self.items[at];
        let live = !is_done(item) || self.folds.is_held(&item.id);
        if live {
            self.layout.unfinished.push(&item.id);
        }
        let open = self.is_open(at, false);
        let boxed = live && !is_nested && self.settings.subagents == Subagents::Cards;
        let peek = !open && self.folds.is_peeked(&item.id);
        let kind = BlockKind::Subagent { boxed, open, peek };
        self.push(Level::Item, at, within, kind);
        // Taken out while it is drawn, so that a log in which one started itself has an end too.
        let Some(items) = self.layout.scopes.remove(id) else {
            return;
        };
        let inner = Within {
            all: true,
            over: !live,
            ..within.inside(Level::Item, at, open)
        };
        if open {
            self.body(&items, &inner);
        } else {
            for &at in &items {
                if let ItemKind::SubagentStarted { subagent_id, .. } = &self.items[at].kind {
                    self.subagent(at, subagent_id, &inner, true);
                }
            }
        }
        self.layout.scopes.insert(id, items);
    }
}

/// What the agent did between two messages of the user's.
struct Stretch<'s> {
    /// The message it starts with, or else the first item of the Turn.
    key: usize,
    items: &'s [usize],
    has_reply: bool,
    is_last: bool,
    time: Option<i64>,
    in_all: Option<i64>,
}

/// Whether an item shows if no setting hides it. Text that hasn't started streaming doesn't.
fn shows(item: &Item) -> bool {
    match &item.kind {
        ItemKind::TurnStarted { .. }
        | ItemKind::ContextUsage { .. }
        | ItemKind::TurnFinished {
            outcome: TurnOutcome::Completed,
        }
        // The agent never read it.
        | ItemKind::UserMessage {
            withdrawn: true, ..
        } => false,
        ItemKind::AssistantMessage { text }
        | ItemKind::Reasoning { text }
        | ItemKind::Plan { text } => !text.trim().is_empty(),
        ItemKind::TodoList { todos } => !todos.is_empty(),
        _ => true,
    }
}

/// Whether `item` starts a Turn of the Thread's own that no message started.
pub(super) fn has_other_cause(item: &Item) -> bool {
    let ItemKind::TurnStarted { cause } = &item.kind else {
        return false;
    };
    item.scope.is_none() && !cause.is_message()
}

/// Whether nothing hides an item: something the user is asked, and errors.
fn always_shows(item: &Item) -> bool {
    let level = NoticeLevel::Error;
    is_request(item) || matches!(item.kind, ItemKind::Notice { level: it, .. } if it == level)
}

/// Whether an item asks the user something.
pub(super) fn is_request(item: &Item) -> bool {
    matches!(
        item.kind,
        ItemKind::ApprovalRequest { .. } | ItemKind::Question { .. }
    )
}

/// Where the work of a tool call or a Subagent has got to.
fn status(item: &Item) -> Option<ItemStatus> {
    match item.kind {
        ItemKind::ToolCall { status, .. } | ItemKind::SubagentStarted { status, .. } => {
            Some(status)
        }
        _ => None,
    }
}

/// Whether a tool call or a Subagent has ended.
pub(crate) fn is_done(item: &Item) -> bool {
    status(item).is_some_and(has_ended)
}

/// Whether work that has got this far is over.
pub(crate) fn has_ended(status: ItemStatus) -> bool {
    matches!(
        status,
        ItemStatus::Completed | ItemStatus::Failed | ItemStatus::Stopped
    )
}

pub(super) fn has_failed(item: &Item) -> bool {
    status(item) == Some(ItemStatus::Failed)
}

/// Where the Turn of the Thread starts that is running, if one is: at its start, or if that isn't
/// among `items` at the first of them. `is_cut` says that items before these may be missing.
pub(crate) fn running_turn(items: &[Item], is_cut: bool) -> Option<usize> {
    let is_start = |item: &Item| matches!(item.kind, ItemKind::TurnStarted { .. });
    let is_end = |item: &Item| matches!(item.kind, ItemKind::TurnFinished { .. });
    // A Subagent's items say nothing about the Thread's Turn.
    let last_boundary = items
        .iter()
        .rposition(|item| item.scope.is_none() && (is_start(item) || is_end(item)));
    match last_boundary {
        Some(at) => is_start(&items[at]).then_some(at),
        // It began before what is held, and nothing here has ended it.
        None => (is_cut && items.iter().any(|item| item.turn_id.is_some())).then_some(0),
    }
}

/// Where the user's messages are that were sent and that the agent hasn't read. One that was sent
/// while nothing went on isn't among them: it starts a Turn, so it is a part of the conversation at
/// once.
pub(crate) fn unread_messages(items: &[Item]) -> Vec<usize> {
    let live = items.iter().enumerate();
    let live = live.filter(|(_, item)| item.scope.is_none() && item.origin == Origin::Live);
    let starts = live.clone().filter_map(|(at, item)| {
        let is_start = matches!(item.kind, ItemKind::TurnStarted { .. });
        Some((item.turn_id.as_ref().filter(|_| is_start)?, at))
    });
    let starts: HashMap<&TurnId, usize> = starts.collect();
    let mut unread = Vec::new();
    let mut is_running = false;
    // Whether an earlier message has no Turn yet, and where the last Turn starts that took one.
    let mut waits = false;
    let mut due = 0;
    // Until something says where the log is, an item with a Turn is in one whose start isn't loaded,
    // or comes right before it.
    let mut is_placed = false;
    for (at, item) in live {
        is_running |= !is_placed && item.turn_id.is_some();
        match &item.kind {
            // What a Fork has from its parent can end with a message, whose Turn isn't there.
            ItemKind::TurnStarted { .. }
            | ItemKind::TurnFinished { .. }
            | ItemKind::ForkOrigin { .. } => {
                is_running = matches!(item.kind, ItemKind::TurnStarted { .. });
                is_placed = true;
            }
            ItemKind::UserMessage {
                withdrawn: false,
                sender,
                ..
            } if item.rewound_by.is_none() => match &item.turn_id {
                Some(turn) => due = due.max(starts.get(turn).copied().unwrap_or_default()),
                None => {
                    if sender.is_none() && (is_running || waits || due > at) {
                        unread.push(at);
                    }
                    waits |= !sender.as_ref().is_some_and(is_note);
                }
            },
            _ => {}
        }
    }
    unread
}

/// Whether a message from Stead goes along with the user's next one, and starts no Turn itself.
fn is_note(sender: &MessageSender) -> bool {
    let MessageSender::Stead { reasons } = sender;
    let mut kinds = reasons.iter().map(|reason| &reason.kind);
    !reasons.is_empty() && kinds.all(|kind| *kind == SteadReasonKind::LostBackgroundWork)
}

/// What the agent did after the thought at `at`, which ended it.
pub(super) fn thought_end(items: &[Item], at: usize) -> Option<&Item> {
    let scope = &items[at].scope;
    let ends = |item: &&Item| {
        item.scope == *scope
            && matches!(
                item.kind,
                ItemKind::AssistantMessage { .. }
                    | ItemKind::Reasoning { .. }
                    | ItemKind::ToolCall { .. }
                    | ItemKind::SubagentStarted { .. }
                    | ItemKind::ApprovalRequest { .. }
                    | ItemKind::Question { .. }
                    | ItemKind::Plan { .. }
                    | ItemKind::TurnStarted { .. }
                    | ItemKind::TurnFinished { .. }
            )
    };
    items[at + 1..].iter().find(ends)
}

/// When Steady recorded an item, in milliseconds. For one that it caught up with, that isn't when it
/// happened.
pub(super) fn created(item: &Item) -> Option<i64> {
    let created = created_at(item.id.as_str())?;
    (item.origin == Origin::Live).then_some(created.unix_millis())
}

/// How long it is from one time to another, if both are known.
pub(super) fn between(from: Option<i64>, to: Option<i64>) -> Option<i64> {
    // A clock may have been set back.
    Some((to? - from?).max(0))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use serde_json::{Value, json};
    use stead_protocol::thread_log::{Entry, Items, ToolKind, fold};

    use super::*;
    use crate::config::CommandOutput;

    /// The items after the first `entries` entries of the log in `tests/fixtures/steered_turn.jsonl`.
    /// It has a short Turn, and one of 53 seconds that the user steers after 38.
    fn steered(entries: usize) -> Items {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/steered_turn.jsonl");
        let log = fs::read_to_string(path).unwrap();
        let log = log.lines().map(|line| serde_json::from_str(line).unwrap());
        folded(log.take(entries))
    }

    const ALL: usize = usize::MAX;

    fn folded(entries: impl IntoIterator<Item = Entry>) -> Items {
        let entries = entries.into_iter();
        entries.fold(Items::new(), |items, entry| fold(items, &entry))
    }

    /// Items of one Turn, each created by `body`.
    fn turn(items: impl IntoIterator<Item = Value>) -> Items {
        let entries = items.into_iter().enumerate().map(|(at, mut item)| {
            item["id"] = format!("i{at}").into();
            item["session_index"] = 0.into();
            if item.get("origin").is_none() {
                item["origin"] = "live".into();
            }
            serde_json::from_value(json!({
                "seq": at + 1,
                "timestamp": "2026-12-24T12:00:00.000Z",
                "turn_id": "turn",
                "body": { "type": "create", "item": item },
            }))
            .unwrap()
        });
        folded(entries)
    }

    fn call(kind: &str, status: &str) -> Value {
        json!({
            "type": "tool_call", "call_id": "c", "tool_name": kind, "tool_kind": kind,
            "input": {}, "title": kind, "output": "", "status": status,
        })
    }

    fn text(kind: &str, text: &str) -> Value {
        json!({ "type": kind, "text": text })
    }

    fn started() -> Value {
        json!({ "type": "turn_started" })
    }

    fn finished() -> Value {
        json!({ "type": "turn_finished", "outcome": { "type": "completed" } })
    }

    /// The start of the Subagent that calls itself `Help`.
    fn helper() -> Value {
        json!({
            "type": "subagent_started", "subagent_id": "s", "description": "Help",
            "harness_ids": [], "status": "in_progress",
        })
    }

    /// `item` as something that this Subagent does.
    fn by_helper(mut item: Value) -> Value {
        item["scope"] = "s".into();
        item
    }

    /// The blocks as an outline: `›` is folded, `⌄` is open, and `…` still shows its last lines.
    fn outline(items: &Items, settings: &Settings, folds: &Folds) -> String {
        let items = items.as_slice();
        let layout = Layout::new(items, settings, folds, None);
        let lines = layout.blocks.iter().map(|block| {
            let item = &items[block.at];
            let words = |text: &str| text.split(' ').take(3).collect::<Vec<_>>().join(" ");
            let what = match (&block.kind, &item.kind) {
                (BlockKind::Worked { work, .. }, _) => {
                    let time = work.time.map(|time| format!(" {}s", time / 1000));
                    let in_all = work.in_all.map(|time| format!(", {}s in all", time / 1000));
                    let count = |count, what| (count > 0).then(|| format!(", {count} {what}"));
                    let parts = [
                        time,
                        count(work.subagents, "Subagent"),
                        count(work.failed, "failed"),
                        in_all,
                    ];
                    let parts: String = parts.into_iter().flatten().collect();
                    format!("Worked{parts}")
                }
                (BlockKind::Calls { counted, .. }, _) => format!("{} calls", counted.len()),
                (
                    _,
                    ItemKind::ToolCall {
                        tool_kind, status, ..
                    },
                ) => {
                    let kind = match tool_kind {
                        ToolKind::Command => "command",
                        ToolKind::Edit => "edit",
                        ToolKind::Read => "read",
                        ToolKind::Search => "search",
                        _ => "other",
                    };
                    let mark = if *status == ItemStatus::Failed {
                        "✗ "
                    } else {
                        ""
                    };
                    format!("{mark}{kind}")
                }
                (_, ItemKind::Reasoning { .. }) => "Thought".to_owned(),
                (
                    BlockKind::Subagent { boxed, .. },
                    ItemKind::SubagentStarted { description, .. },
                ) => {
                    let boxed = if *boxed { "[Subagent]" } else { "Subagent" };
                    format!("{boxed} {description}")
                }
                (_, ItemKind::UserMessage { text, .. }) => format!("> {}", words(text)),
                (_, ItemKind::AssistantMessage { text }) => format!("\"{}\"", words(text)),
                (_, kind) => {
                    let kind = serde_json::to_value(kind).unwrap();
                    kind["type"].as_str().unwrap().to_owned()
                }
            };
            let live = match block.kind {
                BlockKind::Thought { live, .. } | BlockKind::Call { live, .. } => live,
                _ => false,
            };
            let mark = match block.open() {
                Some(true) => " ⌄",
                Some(false) => " ›",
                None => "",
            };
            let live = if live { " …" } else { "" };
            format!("{}{what}{live}{mark}", "  ".repeat(block.depth))
        });
        lines.collect::<Vec<_>>().join("\n")
    }

    #[track_caller]
    fn assert_outline(items: &Items, settings: &Settings, folds: &Folds, expected: &[&str]) {
        assert_eq!(outline(items, settings, folds), expected.join("\n"));
    }

    /// What the first Turn shows once it is over, with the settings that fold it.
    const FIRST: [&str; 3] = ["> Where does the", "Worked 12s ›", "\"It lives in\""];

    fn after_first(rest: &[&'static str]) -> Vec<&'static str> {
        FIRST.iter().chain(rest).copied().collect()
    }

    #[test]
    fn by_default_a_finished_turn_folds_between_the_messages() {
        let settings = Settings::default();
        let expected = after_first(&[
            "> The archive test",
            "Worked 38s, 1 failed ›",
            "\"The test passes\"",
            "> Also have the",
            "Worked 15s, 1 Subagent, 53s in all ›",
            "approval_request",
            "\"The review found\"",
        ]);
        assert_outline(&steered(ALL), &settings, &Folds::default(), &expected);
        // The box above the composer doesn't change what is in the conversation.
        let panel = Settings {
            output: CommandOutput::Panel,
            ..settings
        };
        assert_outline(&steered(ALL), &panel, &Folds::default(), &expected);
    }

    #[test]
    fn full_folds_nothing_and_puts_the_total_underneath() {
        let full = Settings {
            thinking: Thinking::Show,
            tools: ToolCalls::List,
            finished: FinishedTurns::Open,
            ..Settings::default()
        };
        assert_outline(
            &steered(ALL),
            &full,
            &Folds::default(),
            &[
                "> Where does the",
                "read ›",
                "\"It lives in\"",
                "Worked 12s",
                "> The archive test",
                "Thought ⌄",
                "read ›",
                "read ›",
                "search ›",
                "✗ command ›",
                "\"The directory goes\"",
                "Thought ⌄",
                "edit ›",
                "command ›",
                "\"The test passes\"",
                "Worked 38s, 1 failed",
                "> Also have the",
                "Subagent Review the change ›",
                "  Subagent Check the tests ›",
                "command ›",
                "approval_request",
                "command ›",
                "\"The review found\"",
                "Worked 15s, 1 Subagent, 53s in all",
            ],
        );
    }

    #[test]
    fn zen_shows_the_replies_and_what_the_user_is_asked() {
        let zen = Settings {
            thinking: Thinking::Hide,
            tools: ToolCalls::Hide,
            output: CommandOutput::Hide,
            subagents: Subagents::Hide,
            messages: Messages::Hide,
            ..Settings::default()
        };
        let over = after_first(&[
            "> The archive test",
            "Worked 38s ›",
            "\"The test passes\"",
            "> Also have the",
            "Worked 15s, 53s in all ›",
            "approval_request",
            "\"The review found\"",
        ]);
        assert_outline(&steered(ALL), &zen, &Folds::default(), &over);
        // While it runs, the reply before the message that steered it shows.
        let running = after_first(&[
            "> The archive test",
            "\"The test passes\"",
            "> Also have the",
            "approval_request",
        ]);
        assert_outline(&steered(59), &zen, &Folds::default(), &running);
        // No message is the last one until the Turn ends.
        assert_outline(
            &steered(36),
            &zen,
            &Folds::default(),
            &after_first(&["> The archive test"]),
        );
    }

    #[test]
    fn keep_messages_folds_only_the_calls() {
        let settings = Settings {
            tools: ToolCalls::List,
            finished: FinishedTurns::KeepMessages,
            ..Settings::default()
        };
        let expected = [
            "> Where does the",
            "1 calls ›",
            "\"It lives in\"",
            "Worked 12s",
            "> The archive test",
            "Thought ›",
            "4 calls ›",
            "✗ command ›",
            "\"The directory goes\"",
            "Thought ›",
            "2 calls ›",
            "\"The test passes\"",
            "Worked 38s, 1 failed",
            "> Also have the",
            "Subagent Review the change ›",
            "  Subagent Check the tests ›",
            "1 calls ›",
            "approval_request",
            "1 calls ›",
            "\"The review found\"",
            "Worked 15s, 1 Subagent, 53s in all",
        ];
        assert_outline(&steered(ALL), &settings, &Folds::default(), &expected);
    }

    /// The outline of the running Turn, from the message that started it on.
    #[track_caller]
    fn assert_running(entries: usize, settings: &Settings, expected: &[&str]) {
        let shown = outline(&steered(entries), settings, &Folds::default());
        let (_, shown) = shown.split_once("> The archive test").unwrap();
        assert_eq!(shown.trim_start_matches('\n'), expected.join("\n"));
    }

    #[test]
    fn thinking_says_what_shows_of_a_thought() {
        let with = |thinking| Settings {
            thinking,
            ..Settings::default()
        };
        // It is live until the agent goes on to something else.
        assert_running(13, &with(Thinking::Collapse), &["Thought … ›"]);
        assert_running(13, &with(Thinking::Show), &["Thought … ⌄"]);
        assert_running(13, &with(Thinking::Hide), &[]);
        assert_running(18, &with(Thinking::Collapse), &["Thought ›", "1 calls ›"]);
        assert_running(18, &with(Thinking::Show), &["Thought ⌄", "1 calls ›"]);
        assert_running(18, &with(Thinking::Hide), &["1 calls ›"]);
    }

    #[test]
    fn tools_says_which_calls_show_and_how() {
        let with = |tools| Settings {
            tools,
            thinking: Thinking::Hide,
            messages: Messages::Hide,
            ..Settings::default()
        };
        // The second run of tests goes on.
        assert_running(
            33,
            &with(ToolCalls::Group),
            &["5 calls ›", "✗ command ›", "command … ›"],
        );
        assert_running(
            33,
            &with(ToolCalls::List),
            &[
                "read ›",
                "read ›",
                "search ›",
                "✗ command ›",
                "edit ›",
                "command … ›",
            ],
        );
        assert_running(
            33,
            &with(ToolCalls::Failed),
            &["✗ command ›", "command … ›"],
        );
        assert_running(33, &with(ToolCalls::Hide), &[]);
        assert_running(35, &with(ToolCalls::Group), &["6 calls ›", "✗ command ›"]);
        assert_running(35, &with(ToolCalls::Failed), &["✗ command ›"]);
    }

    #[test]
    fn a_thought_between_two_runs_of_calls_splits_them_unless_it_is_hidden() {
        let items = turn([
            started(),
            call("read", "completed"),
            text("reasoning", "Hm."),
            call("read", "completed"),
            // It hasn't started streaming.
            text("reasoning", " "),
            call("read", "completed"),
        ]);
        let shown = Settings::default();
        let hidden = Settings {
            thinking: Thinking::Hide,
            ..Settings::default()
        };
        let folds = Folds::default();
        assert_outline(
            &items,
            &shown,
            &folds,
            &["1 calls ›", "Thought ›", "2 calls ›"],
        );
        assert_outline(&items, &hidden, &folds, &["3 calls ›"]);
    }

    #[test]
    fn subagents_says_how_they_show() {
        let with = |subagents| Settings {
            subagents,
            thinking: Thinking::Hide,
            tools: ToolCalls::Hide,
            messages: Messages::Hide,
            ..Settings::default()
        };
        let reply = ["\"The test passes\"", "> Also have the"];
        let running = |subagents: &[&'static str]| [&reply[..], subagents].concat();
        let nested = "  Subagent Check the tests ›";
        assert_running(
            47,
            &with(Subagents::Rows),
            &running(&["Subagent Review the change ›", nested]),
        );
        assert_running(
            47,
            &with(Subagents::Cards),
            &running(&["[Subagent] Review the change ›", nested]),
        );
        assert_running(47, &with(Subagents::Hide), &running(&[]));
        assert_running(
            53,
            &with(Subagents::Cards),
            &running(&["Subagent Review the change ›", nested]),
        );
    }

    #[test]
    fn requests_and_errors_always_show_wherever_they_are() {
        let zen = Settings {
            thinking: Thinking::Hide,
            tools: ToolCalls::Hide,
            subagents: Subagents::Hide,
            messages: Messages::Hide,
            ..Settings::default()
        };
        let notice = |level| json!({ "type": "notice", "level": level, "text": "Oh" });
        let started_one = json!({
            "type": "subagent_started", "subagent_id": "s", "description": "Help",
            "harness_ids": [], "status": "in_progress",
        });
        let mut question = json!({ "type": "question", "request_id": "q", "prompts": [] });
        question["scope"] = "s".into();
        let mut approval = call("command", "pending");
        approval["type"] = "approval_request".into();
        approval["request_id"] = "r".into();
        approval["can_always_allow"] = false.into();
        let mut inside = text("assistant_message", "Inside");
        inside["scope"] = "s".into();
        let failure = json!({ "type": "turn_finished", "outcome": { "type": "failed" } });
        let items = turn([
            started(),
            started_one,
            question,
            inside,
            approval,
            notice("warning"),
            notice("error"),
            text("assistant_message", "Sorry"),
            failure,
        ]);
        let expected = [
            "Worked ›",
            "question",
            "approval_request",
            "notice",
            "\"Sorry\"",
            "turn_finished",
        ];
        assert_outline(&items, &zen, &Folds::default(), &expected);
    }

    #[test]
    fn a_turn_without_work_has_nothing_to_fold() {
        let items = turn([started(), text("assistant_message", "Hi"), finished()]);
        let folds = Folds::default();
        assert_outline(&items, &Settings::default(), &folds, &["\"Hi\""]);
        // What the agent said before it went on is no reply.
        let items = turn([
            started(),
            text("assistant_message", "First"),
            call("read", "completed"),
            finished(),
        ]);
        assert_outline(&items, &Settings::default(), &folds, &["Worked ›"]);
    }

    /// Opens or folds a block of the conversation, as the app does.
    fn set(items: &Items, settings: &Settings, folds: &mut Folds, block: &BlockId, open: bool) {
        keep_open(items, settings, folds);
        let items = items.as_slice();
        let layout = Layout::new(items, settings, folds, None);
        let is_it = |it: &&Block| it.level == block.level && items[it.at].id == block.item;
        let found = layout.blocks.iter().find(is_it).expect("the block shows");
        let inside = layout.inside(found, items);
        folds.set(block, &inside, open);
    }

    /// Notes what is open, as the app does after every change.
    fn keep_open(items: &Items, settings: &Settings, folds: &mut Folds) {
        let items = items.as_slice();
        let layout = Layout::new(items, settings, folds, None);
        let open = layout.open_blocks().map(|block| {
            let item = items[block.at].id.clone();
            let level = block.level;
            (BlockId { level, item }, layout.inside(block, items))
        });
        let open = open.collect();
        folds.keep_open(open);
    }

    fn named(items: &Items, level: Level, at: usize) -> BlockId {
        let item = items.as_slice()[at].id.clone();
        BlockId { level, item }
    }

    #[test]
    fn a_block_opens_by_one_level_and_shows_what_is_hidden() {
        let zen = Settings {
            thinking: Thinking::Hide,
            tools: ToolCalls::Hide,
            messages: Messages::Hide,
            ..Settings::default()
        };
        let items = turn([
            started(),
            text("reasoning", "Hm."),
            text("assistant_message", "First"),
            call("read", "completed"),
            call("command", "failed"),
            text("assistant_message", "Last"),
            finished(),
        ]);
        let mut folds = Folds::default();
        let work = named(&items, Level::Turn, 0);
        set(&items, &zen, &mut folds, &work, true);
        let opened = [
            "Worked ⌄",
            "  Thought ›",
            "  \"First\"",
            "  2 calls ›",
            "  ✗ command ›",
            "\"Last\"",
        ];
        assert_outline(&items, &zen, &folds, &opened);

        let calls = named(&items, Level::Calls, 3);
        set(&items, &zen, &mut folds, &calls, true);
        let read = named(&items, Level::Item, 3);
        set(&items, &zen, &mut folds, &read, true);
        let opened = [
            "Worked ⌄",
            "  Thought ›",
            "  \"First\"",
            "  2 calls ⌄",
            "    read ⌄",
            "    ✗ command ›",
            "\"Last\"",
        ];
        assert_outline(&items, &zen, &folds, &opened);
        set(&items, &zen, &mut folds, &work, false);
        assert_outline(&items, &zen, &folds, &["Worked ›", "\"Last\""]);
        // What was in it folded with it.
        set(&items, &zen, &mut folds, &work, true);
        let opened = [
            "Worked ⌄",
            "  Thought ›",
            "  \"First\"",
            "  2 calls ›",
            "  ✗ command ›",
            "\"Last\"",
        ];
        assert_outline(&items, &zen, &folds, &opened);
    }

    #[test]
    fn what_is_open_stays_open_when_what_it_is_in_would_fold() {
        let running = [
            started(),
            text("reasoning", "Hm."),
            call("read", "completed"),
            call("command", "in_progress"),
        ];
        let items = turn(running.clone());
        let mut folds = Folds::default();
        let settings = Settings::default();
        let command = named(&items, Level::Item, 3);
        set(&items, &settings, &mut folds, &command, true);
        let expected = ["Thought ›", "1 calls ›", "command … ⌄"];
        assert_outline(&items, &settings, &folds, &expected);

        let mut over = running.to_vec();
        over[3] = call("command", "completed");
        over.extend([text("assistant_message", "Done"), finished()]);
        let items = turn(over);
        let expected = [
            "Worked ⌄",
            "  Thought ›",
            "  2 calls ⌄",
            "    read ›",
            "    command ⌄",
            "\"Done\"",
        ];
        assert_outline(&items, &settings, &folds, &expected);
        // Folding it leaves what it is in as it is.
        set(&items, &settings, &mut folds, &command, false);
        let expected = expected.map(|line| line.replace("command ⌄", "command ›"));
        let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
        assert_outline(&items, &settings, &folds, &expected);
    }

    #[test]
    fn what_is_open_in_a_subagent_keeps_the_turn_open() {
        let mut folds = Folds::default();
        let running = steered(47);
        let nested = running.as_slice().iter().rfind(|item| {
            matches!(&item.kind, ItemKind::SubagentStarted { description, .. }
                if description == "Check the tests")
        });
        let item = nested.unwrap().id.clone();
        let level = Level::Item;
        let block = BlockId { level, item };
        set(&running, &Settings::default(), &mut folds, &block, true);
        let shown = outline(&steered(ALL), &Settings::default(), &folds);
        let expected = "Worked 15s, 1 Subagent, 53s in all ⌄\n  Subagent Review the change ›\n    \
                        Subagent Check the tests ⌄\n      1 calls ›";
        assert!(shown.contains(expected), "{shown}");
    }

    #[test]
    fn an_open_run_of_calls_stays_open_when_the_thoughts_that_were_hidden_in_it_show() {
        let settings = Settings {
            thinking: Thinking::Hide,
            ..Settings::default()
        };
        let mut log = vec![
            started(),
            call("read", "completed"),
            text("reasoning", "Hm."),
            call("command", "completed"),
        ];
        let items = turn(log.clone());
        let mut folds = Folds::default();
        let run = named(&items, Level::Calls, 1);
        set(&items, &settings, &mut folds, &run, true);
        let expected = ["2 calls ⌄", "  read ›", "  command ›"];
        assert_outline(&items, &settings, &folds, &expected);
        log.extend([
            text("assistant_message", "Now this"),
            call("edit", "completed"),
            finished(),
        ]);
        let expected = [
            "Worked ⌄",
            "  1 calls ⌄",
            "    read ›",
            "  Thought ›",
            "  1 calls ⌄",
            "    command ›",
            "  \"Now this\"",
            "  1 calls ›",
        ];
        assert_outline(&turn(log), &settings, &folds, &expected);
    }

    /// Hides what is between two runs of calls.
    fn only_calls() -> Settings {
        Settings {
            thinking: Thinking::Hide,
            messages: Messages::Hide,
            ..Settings::default()
        }
    }

    #[test]
    fn a_call_that_joined_an_open_run_stays_open_when_a_thought_splits_it_off() {
        let settings = only_calls();
        let mut log = vec![started(), call("read", "completed")];
        let mut folds = Folds::default();
        let items = turn(log.clone());
        let run = named(&items, Level::Calls, 1);
        set(&items, &settings, &mut folds, &run, true);
        log.extend([text("reasoning", "Hm."), call("command", "completed")]);
        keep_open(&turn(log.clone()), &settings, &mut folds);
        log.push(finished());
        let items = turn(log);
        let expected = [
            "Worked ⌄",
            "  1 calls ⌄",
            "    read ›",
            "  Thought ›",
            "  1 calls ⌄",
            "    command ›",
        ];
        assert_outline(&items, &settings, &folds, &expected);
        // The two are runs of their own now.
        set(&items, &settings, &mut folds, &run, false);
        let expected = [
            "Worked ⌄",
            "  1 calls ›",
            "  Thought ›",
            "  1 calls ⌄",
            "    command ›",
        ];
        assert_outline(&items, &settings, &folds, &expected);
    }

    #[test]
    fn a_run_opens_without_the_ones_after_it() {
        let work = [
            call("read", "completed"),
            text("reasoning", "Hm."),
            text("assistant_message", "Then this"),
            call("command", "completed"),
        ];
        let runs = [
            "  1 calls ⌄",
            "    read ›",
            "  Thought ›",
            "  \"Then this\"",
            "  1 calls ›",
        ];
        let settings = only_calls();
        let mut log = vec![started()];
        log.extend(work.clone());
        log.extend([text("assistant_message", "Done"), finished()]);
        let items = turn(log);
        let mut folds = Folds::default();
        let first = named(&items, Level::Turn, 0);
        set(&items, &settings, &mut folds, &first, true);
        let run = named(&items, Level::Calls, 1);
        set(&items, &settings, &mut folds, &run, true);
        let expected = [&["Worked ⌄"], &runs[..], &["\"Done\""]].concat();
        assert_outline(&items, &settings, &folds, &expected);

        let mut log = vec![started(), helper()];
        log.extend(work.map(by_helper));
        let items = turn(log);
        let mut folds = Folds::default();
        let subagent = named(&items, Level::Item, 1);
        set(&items, &settings, &mut folds, &subagent, true);
        let run = named(&items, Level::Calls, 2);
        set(&items, &settings, &mut folds, &run, true);
        let expected = [&["Subagent Help ⌄"], &runs[..]].concat();
        assert_outline(&items, &settings, &folds, &expected);
    }

    #[test]
    fn a_folded_run_does_not_hide_a_call_that_was_opened_since() {
        let settings = Settings::default();
        let log = |status| {
            turn([
                started(),
                call("read", "completed"),
                call("command", status),
            ])
        };
        let items = log("in_progress");
        let mut folds = Folds::default();
        let run = named(&items, Level::Calls, 1);
        set(&items, &settings, &mut folds, &run, true);
        set(&items, &settings, &mut folds, &run, false);
        let command = named(&items, Level::Item, 2);
        set(&items, &settings, &mut folds, &command, true);
        let done = log("completed");
        folds.held = Some(HashSet::from([command.item.clone()]));
        let held = ["1 calls ›", "command … ⌄"];
        assert_outline(&done, &settings, &folds, &held);
        folds.held = None;
        let joined = ["2 calls ⌄", "  read ›", "  command ⌄"];
        assert_outline(&done, &settings, &folds, &joined);
        // Now it is in the run that folds.
        set(&done, &settings, &mut folds, &run, false);
        assert_outline(&done, &settings, &folds, &["2 calls ›"]);
    }

    #[test]
    fn what_was_open_in_a_folded_block_does_not_keep_the_turn_open() {
        let settings = Settings::default();
        let mut nested = helper();
        nested["subagent_id"] = "n".into();
        let mut in_nested = call("read", "completed");
        in_nested["scope"] = "n".into();
        let mut log = vec![
            started(),
            call("read", "completed"),
            helper(),
            by_helper(call("command", "completed")),
            by_helper(nested),
            in_nested,
        ];
        let running = turn(log.clone());
        log.push(finished());
        let over = turn(log);
        let run = |at| named(&running, Level::Calls, at);
        let item = |at| named(&running, Level::Item, at);
        // What is opened, from the outermost, and the one that is folded then.
        for (opened, folded) in [
            (vec![run(1), item(1)], run(1)),
            (vec![item(2), run(3), item(3)], item(2)),
            (vec![item(4), run(5), item(5)], item(4)),
            (vec![item(2), item(4), run(5), item(5)], item(2)),
        ] {
            let mut folds = Folds::default();
            for block in &opened {
                set(&running, &settings, &mut folds, block, true);
            }
            assert!(outline(&over, &settings, &folds).starts_with("Worked, 1 Subagent ⌄"));
            set(&running, &settings, &mut folds, &folded, false);
            assert!(!folds.has_open(), "{opened:?}");
            let expected = ["Worked, 1 Subagent ›"];
            assert_outline(&over, &settings, &folds, &expected);
        }
    }

    #[test]
    fn a_turn_folds_whatever_the_settings_were_when_something_in_it_opened() {
        let items = turn([started(), call("read", "completed"), finished()]);
        let mut folds = Folds::default();
        let group = Settings::default();
        let work = named(&items, Level::Turn, 0);
        set(&items, &group, &mut folds, &work, true);
        let run = named(&items, Level::Calls, 1);
        set(&items, &group, &mut folds, &run, true);
        let list = Settings {
            tools: ToolCalls::List,
            ..Settings::default()
        };
        assert_outline(&items, &list, &folds, &["Worked ⌄", "  read ›"]);
        set(&items, &list, &mut folds, &work, false);
        assert_outline(&items, &list, &folds, &["Worked ›"]);
    }

    #[test]
    fn what_is_held_keeps_its_form() {
        let running = steered(47);
        let settings = Settings {
            subagents: Subagents::Cards,
            ..Settings::default()
        };
        let mut folds = Folds::default();
        let layout = Layout::new(running.as_slice(), &settings, &folds, None);
        let unfinished = layout.unfinished.into_iter().cloned().collect();
        let turns = layout.unfinished_turns.into_iter().cloned().collect();
        let before = outline(&running, &settings, &folds);
        folds.held = Some(unfinished);
        folds.held_turns = turns;
        assert_eq!(outline(&running, &settings, &folds), before);
        let after = outline(&steered(ALL), &settings, &folds);
        // The commit began and ended afterwards.
        let since = "\napproval_request\n1 calls ›\n\"The review found\"";
        assert_eq!(after, format!("{before}{since}"));
    }

    #[test]
    fn a_plan_that_waits_for_the_user_stays_out_of_the_finished_turn() {
        let items = turn([
            started(),
            call("read", "completed"),
            text("plan", "1. Fix it"),
            text("assistant_message", "What do you say?"),
            finished(),
        ]);
        let settings = Settings::default();
        let mut folds = Folds::default();
        let plan = items.as_slice()[2].id.clone();
        let layout = Layout::new(items.as_slice(), &settings, &folds, Some(&plan));
        assert_eq!(layout.unfinished, [&plan]);
        assert_eq!(layout.blocks.len(), 3);
        let folded = ["Worked ›", "\"What do you\""];
        assert_outline(&items, &settings, &folds, &folded);
        // It was answered from another Device while the user reads back.
        folds.held = Some(HashSet::from([plan]));
        let held = [folded[0], "plan", folded[1]];
        assert_outline(&items, &settings, &folds, &held);
    }

    #[test]
    fn a_subagent_that_started_itself_ends() {
        let mut own = json!({
            "type": "subagent_started", "subagent_id": "s", "description": "Loop",
            "harness_ids": [], "status": "in_progress",
        });
        let first = own.clone();
        own["scope"] = "s".into();
        let items = turn([started(), first, own]);
        let expected = ["Subagent Loop ›", "  Subagent Loop ›"];
        assert_outline(&items, &Settings::default(), &Folds::default(), &expected);
    }
}
