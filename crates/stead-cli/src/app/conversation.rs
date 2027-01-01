//! Reading the open Thread's conversation: scrolling, the cursor, and what the user opens and folds.
//!
//! Scrolled up, the conversation stays where it is. What was on the screen keeps its form too, until
//! the user is back at the end.

use ratatui::layout::Size;
use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread_log::{Entry, EntryBody, ItemId, ItemKind, Items, Patch};

use super::open_thread::Sought;
use super::pointer::WHEEL_LINES;
use super::{App, Effect, Focus};
use crate::config::Edit;
use crate::opener::resolve_local_image_path;
use crate::render;
use crate::render::conversation::{self, Placed};
use crate::render::folding::{BlockId, Level};
use crate::render::markdown;
use crate::text::{counted, printable};

/// The items of the block under the cursor.
pub(super) enum BlockItems {
    /// The block is one item's.
    One(ItemId),
    /// The block folds these.
    Many(Vec<ItemId>),
    /// The block is a pull request's card, which is no item.
    Card,
}

/// The most lines of output that a key sets. `config.toml` can have more.
const MOST_OUTPUT_LINES: u16 = 50;

/// The blocks on the screen, and one or more around them, in rows from the end of the conversation.
struct Screen {
    /// From the last one up.
    blocks: Vec<Placed>,
    /// How many rows there are from the first one that shows on.
    top: usize,
    /// How many rows are below the last one that shows.
    scroll: usize,
    height: usize,
}

impl Screen {
    fn shows(&self, block: &Placed) -> bool {
        block.end < self.top && block.start > self.scroll
    }

    /// How many rows below the top of the screen a block starts.
    fn row_of(&self, block: &Placed) -> isize {
        self.top.cast_signed() - block.start.cast_signed()
    }
}

impl App {
    pub(super) fn conversation_size(&self) -> Size {
        render::conversation_size(&self.view(), self.size)
    }

    pub(super) fn page_height(&self) -> usize {
        usize::from(self.conversation_size().height).max(1)
    }

    /// How many rows below the top of the screen the block starts, if it is on it.
    pub(super) fn row_of(&self, block: &BlockId) -> Option<isize> {
        let screen = self.screen();
        let placed = screen.blocks.iter().find(|placed| placed.id == *block)?;
        Some(screen.row_of(placed).max(0))
    }

    fn screen(&self) -> Screen {
        let size = self.conversation_size();
        let view = self.view();
        let height = usize::from(size.height);
        let end = view.scroll.saturating_add(height);
        let (blocks, total) = conversation::placed(&view, size, end);
        Screen {
            blocks,
            top: end.min(total),
            scroll: view.scroll,
            height,
        }
    }

    /// Where the block that has the cursor is on the screen, if there is one.
    fn cursor_on(&self, screen: &Screen) -> Option<usize> {
        let view = self.view();
        let shown = conversation::window(&view, self.conversation_size());
        let cursor = conversation::cursor(&view, &shown)?;
        screen.blocks.iter().position(|block| block.id == *cursor)
    }

    pub(super) fn block_at_cursor(&self) -> Option<Placed> {
        let mut screen = self.screen();
        let at = self.cursor_on(&screen)?;
        Some(screen.blocks.swap_remove(at))
    }

    /// The items of the block that has the cursor.
    pub(super) fn block_items(&self) -> Option<BlockItems> {
        let block = self.block_at_cursor()?.id;
        match block.level {
            Level::Item => Some(BlockItems::One(block.item)),
            Level::Turn | Level::Calls => {
                let mut items = conversation::inside(&self.view(), &block);
                items.push(block.item);
                Some(BlockItems::Many(items))
            }
            Level::PullRequest => Some(BlockItems::Card),
        }
    }

    pub(super) fn put_cursor_on(&mut self, block: BlockId) {
        self.set_focus(Focus::Conversation);
        self.set_cursor(Some(block));
    }

    pub(super) fn set_cursor(&mut self, block: Option<BlockId>) {
        if let Some(thread) = &mut self.thread {
            thread.reading_mut().folds.cursor = block;
        }
    }

    fn scroll_to(&mut self, scroll: usize) {
        if let Some(thread) = &mut self.thread {
            thread.reading_mut().scroll = scroll;
        }
        self.clamp_scroll();
    }

    pub(super) fn scroll_up(&mut self, lines: usize) {
        self.scroll_to(self.view().scroll.saturating_add(lines));
        if let Some(thread) = &mut self.thread {
            thread.older.wanted = true;
        }
    }

    /// Asks for older items, if the user has scrolled up to the oldest one held.
    pub(super) fn load_older_if_wanted(&mut self) -> Option<Effect> {
        let thread = self.thread.as_mut()?;
        let wanted = std::mem::take(&mut thread.older.wanted);
        // All of a Subagent's items come after the one that started it, which is held.
        let in_thread = thread.subagents.is_empty();
        if !wanted || !in_thread || !thread.older.possible || thread.older.loading {
            return None;
        }
        let subscription = thread.subscription?;
        self.shows_first_row()
            .then(|| self.load_older(subscription))
    }

    /// Asks for older items while a Subagent's that are held have no start to show under.
    pub(super) fn load_missing_starts(&mut self) -> Option<Effect> {
        let thread = self.thread.as_ref()?;
        let subscription = thread.subscription?;
        let lacks = !thread.older.loading && thread.lacks_a_start();
        lacks.then(|| self.load_older(subscription))
    }

    pub(super) fn load_older(&mut self, subscription: SubscriptionId) -> Effect {
        if let Some(thread) = &mut self.thread {
            thread.older.loading = true;
        }
        Effect::LoadOlder(subscription)
    }

    fn shows_first_row(&self) -> bool {
        let size = self.conversation_size();
        let view = self.view();
        let end = view.scroll.saturating_add(size.height.into());
        conversation::height(&view, size, end.saturating_add(1)) <= end
    }

    /// Moves the cursor to the top of the screen if the block that had it isn't on it any more,
    /// as when older items change which block that is.
    pub(super) fn keep_cursor_on_screen(&mut self) {
        let screen = self.screen();
        let Some(cursor) = &self.view().folds.cursor else {
            return;
        };
        let mut shown = screen.blocks.iter().rev().filter(|it| screen.shows(it));
        let top = shown.clone().next().map(|block| block.id.clone());
        if !shown.any(|block| block.id == *cursor) {
            self.set_cursor(top);
        }
    }

    /// Puts a page of older items before the ones held, and keeps open what was.
    pub(super) fn put_before(&mut self, items: Items, has_older: bool) {
        let settings = &self.loaded.config.conversation;
        if let Some(thread) = &mut self.thread {
            let folds = &thread.main.folds;
            let open = conversation::open_turns(&thread.items, settings, folds);
            thread.put_before(items, has_older);
            let folds = &mut thread.main.folds;
            conversation::open_turns_again(&thread.items, settings, folds, &open);
        }
    }

    pub(super) fn scroll_down(&mut self, lines: usize) {
        self.scroll_to(self.view().scroll.saturating_sub(lines));
    }

    /// Keeps the conversation from scrolling past its first line.
    pub(super) fn clamp_scroll(&mut self) {
        let view = self.view();
        if view.scroll == 0 {
            return;
        }
        let size = self.conversation_size();
        let height = usize::from(size.height);
        let enough = view.scroll.saturating_add(height);
        let rows = conversation::height(&view, size, enough);
        let scroll = view.scroll.min(rows.saturating_sub(height));
        if let Some(thread) = &mut self.thread {
            thread.reading_mut().scroll = scroll;
        }
    }

    /// Puts the cursor on the request or search hit that the Thread was opened for, once its log
    /// is here, loading older pages if needed and opening enclosing Subagent Views or folded blocks
    /// around a search hit.
    pub(super) fn go_to_sought(&mut self) -> Option<Effect> {
        let thread = self.thread.as_mut()?;
        if !thread.loaded {
            return None;
        }
        let sought = thread.sought.clone()?;
        let item = sought.item().clone();
        if thread.items.get(&item).is_none() {
            if thread.older.possible {
                let subscription = thread.subscription?;
                return (!thread.older.loading).then(|| self.load_older(subscription));
            }
            thread.sought = None;
            self.inform(sought.missing_message().to_owned());
            return None;
        }
        if matches!(sought, Sought::Item(_))
            && thread.items.get(&item).is_some_and(|it| it.scope.is_some())
            && thread.lacks_a_start()
        {
            return self.load_missing_starts();
        }
        thread.sought = None;
        if matches!(sought, Sought::Item(_)) {
            let mut chain = self.with_its_subagents(&item);
            chain.remove(0);
            chain.reverse();
            for start_item in chain {
                self.reveal_item(&start_item);
                let block = BlockId {
                    level: Level::Item,
                    item: start_item,
                };
                self.open_subagent(block);
            }
            self.reveal_item(&item);
        }
        let block = BlockId {
            level: Level::Item,
            item,
        };
        let size = self.conversation_size();
        let start = conversation::start_of(&self.view(), size, &block);
        self.set_cursor(Some(block));
        if let Some(start) = start {
            self.bring_on_screen(start);
            self.hold_or_let_go();
        }
        None
    }

    /// Moves the cursor down. What doesn't fit on the screen scrolls first.
    pub(super) fn next_block(&mut self) {
        let screen = self.screen();
        let Some(at) = self.cursor_on(&screen) else {
            return;
        };
        if screen.blocks[at].end < screen.scroll {
            return self.scroll_down(WHEEL_LINES);
        }
        let Some(next) = at.checked_sub(1).map(|at| &screen.blocks[at]) else {
            // The last card is as far down as it goes.
            if screen.blocks[at].id.level == Level::PullRequest {
                return;
            }
            return self.last_block();
        };
        self.set_cursor(Some(next.id.clone()));
        let starts_at_top = next.start.saturating_sub(screen.height);
        // What comes after the last one shows with it.
        let end = if at == 1 { 0 } else { next.end };
        self.scroll_to(screen.scroll.min(end.max(starts_at_top)));
    }

    /// Moves the cursor up. What doesn't fit on the screen scrolls first.
    pub(super) fn previous_block(&mut self) {
        let screen = self.screen();
        let Some(at) = self.cursor_on(&screen) else {
            return;
        };
        if screen.blocks[at].start > screen.top {
            return self.scroll_up(WHEEL_LINES);
        }
        let Some(next) = screen.blocks.get(at + 1) else {
            return self.first_block();
        };
        self.set_cursor(Some(next.id.clone()));
        let starts_at_top = next.start.saturating_sub(screen.height);
        self.scroll_to(screen.scroll.max(next.end.min(starts_at_top)));
    }

    pub(super) fn first_block(&mut self) {
        self.scroll_up(usize::MAX);
        let mut screen = self.screen();
        self.set_cursor(screen.blocks.pop().map(|block| block.id));
    }

    pub(super) fn last_block(&mut self) {
        self.scroll_to(0);
        // Without one it is on the last, whichever comes.
        self.set_cursor(None);
    }

    /// Opens the block that has the cursor by one level, or folds it. A Subagent opens in its own
    /// View, a pull request's card in the browser, and a message or open tool call with openable
    /// files opens the file (or asks which one when there are several).
    pub(super) fn open_or_fold_block(&mut self) -> Option<Effect> {
        self.toggle_or_open(true)
    }

    /// Toggles the open/folded state of the block at the cursor (or opens a Subagent View or PR
    /// URL), without intercepting openable files. Used for clicking a block's toggle header and
    /// reverting a toggle on drag.
    pub(super) fn toggle_block(&mut self) -> Option<Effect> {
        self.toggle_or_open(false)
    }

    fn toggle_or_open(&mut self, open_files: bool) -> Option<Effect> {
        let block = self.block_at_cursor()?;
        if block.id.level == Level::PullRequest {
            return Some(Effect::OpenUrl(block.id.item.as_str().to_owned()));
        }
        if self.is_subagent(&block.id) {
            self.open_subagent(block.id);
            return None;
        }
        if open_files && block.open != Some(false) {
            let files = conversation::openable_files(&self.view(), &block.id);
            match files.as_slice() {
                [] => {}
                [file] => return Some(self.open_file(file.target.clone())),
                _ => {
                    self.open_files_picker(files);
                    return None;
                }
            }
        }
        if let Some(open) = block.open {
            self.set_open(block.id, !open);
        }
        None
    }

    /// Resolves the working directory used for relative paths in the given Thread.
    pub(super) fn thread_image_cwd(
        &self,
        thread_id: &stead_protocol::thread_log::ThreadId,
    ) -> String {
        self.index
            .thread(thread_id)
            .map(|record| record.cwd.clone())
            .filter(|cwd| !cwd.is_empty())
            .unwrap_or_else(|| self.cwd.clone())
    }

    /// Asks to inspect any uncached local markdown image paths in the open Thread.
    pub(super) fn refresh_local_images(&mut self) -> Vec<Effect> {
        self.inspect_images_for(ImageScope::All, false)
    }

    /// Asks to inspect local markdown image paths introduced or finalized by a live `entry`,
    /// re-probing cached entries so newly created or updated files refresh without reopening.
    pub(super) fn inspect_entry_images(&mut self, entry: &Entry) -> Vec<Effect> {
        match &entry.body {
            EntryBody::Create { item } if matches!(item.kind, ItemKind::TurnFinished { .. }) => {
                match entry.turn_id.as_ref() {
                    Some(turn_id) => self.inspect_images_for(ImageScope::Turn(turn_id), true),
                    None => self.inspect_images_for(ImageScope::All, true),
                }
            }
            EntryBody::Create { item }
                if assistant_text(item).is_some_and(|t| t.contains("![")) =>
            {
                self.inspect_images_for(ImageScope::Item(&item.id), true)
            }
            EntryBody::Patch {
                patch: Patch::AppendText { text },
                ..
            } if text.contains(')') || text.contains('\n') => {
                let item_id = stead_protocol::thread_log::changed_item(entry);
                self.inspect_images_for(ImageScope::Item(&item_id), true)
            }
            _ => Vec::new(),
        }
    }

    fn inspect_images_for(&mut self, scope: ImageScope<'_>, reprobe: bool) -> Vec<Effect> {
        let Some(thread_id) = self.thread.as_ref().map(|thread| thread.id.clone()) else {
            return Vec::new();
        };
        let cwd = self.thread_image_cwd(&thread_id);
        let Some(thread) = &mut self.thread else {
            return Vec::new();
        };
        if thread.image_cwd != cwd {
            thread.local_images.clear();
            thread.image_cwd = cwd;
        }
        let mut effects = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        let items: Vec<&stead_protocol::thread_log::Item> = match scope {
            ImageScope::Item(id) => thread.items.get(id).into_iter().collect(),
            ImageScope::Turn(turn_id) => thread
                .items
                .as_slice()
                .iter()
                .filter(|item| item.turn_id.as_ref() == Some(turn_id))
                .collect(),
            ImageScope::All => thread.items.as_slice().iter().collect(),
        };
        for item in items {
            if let Some(text) = assistant_text(item) {
                collect_image_effects(
                    text,
                    &thread.image_cwd,
                    &thread.local_images,
                    reprobe,
                    &mut seen,
                    &mut effects,
                );
            }
        }
        effects
    }

    /// Scrolls so that the row with this many rows from it on is on the screen, about halfway
    /// down if it wasn't.
    pub(super) fn bring_on_screen(&mut self, from_end: usize) {
        let height = self.page_height();
        let scroll = self.view().scroll;
        if from_end <= scroll || from_end > scroll.saturating_add(height) {
            self.scroll_to(from_end.saturating_sub(height / 2 + 1));
        }
    }

    /// Puts what the block at the cursor says on the clipboard.
    pub(super) fn copy_item(&mut self) -> Option<Effect> {
        let block = self.block_at_cursor()?;
        let Some(text) = conversation::text_of(&self.view(), &block.id) else {
            self.inform("There is nothing to copy there".to_owned());
            return None;
        };
        self.inform("Copied".to_owned());
        // What is pasted into a terminal mustn't act on it.
        Some(Effect::Copy(printable(&text)))
    }

    pub(super) fn copy_thread_id(&mut self) -> Option<Effect> {
        let id = self.thread.as_ref()?.id.to_string();
        self.inform("Copied the Thread id".to_owned());
        Some(Effect::Copy(id))
    }

    /// Opens every finished Turn, or if they are all open folds them all.
    pub(super) fn open_or_fold_turns(&mut self) {
        let turns = conversation::turns(&self.view());
        let open = turns.iter().any(|(_, open, _)| !open);
        let cursor = self.block_at_cursor();
        let row = |id: &BlockId| Some((id.clone(), self.row_of(id)?));
        // The cursor's block keeps its row, or else the Turn that it folds into does.
        let around = cursor.iter().flat_map(|it| it.around.first());
        let kept = cursor.iter().map(|it| &it.id).chain(around);
        let kept: Vec<(BlockId, isize)> = kept.filter_map(row).collect();
        self.keep_open();
        if let Some(thread) = &mut self.thread {
            let folds = &mut thread.reading_mut().folds;
            for (block, _, inside) in &turns {
                folds.set(block, inside, open);
            }
        }
        if self.view().scroll > 0 {
            self.keep(&kept);
        }
        let view = self.view();
        let size = self.conversation_size();
        let is_there = |id| conversation::start_of(&view, size, id).is_some();
        let cursor = kept.iter().map(|(id, _)| id).find(|id| is_there(id));
        let cursor = cursor.cloned();
        self.set_cursor(cursor);
    }

    /// Shows the last activity of the Subagent at the cursor under it, or no longer.
    pub(super) fn peek(&mut self) {
        let Some(block) = self.block_at_cursor() else {
            return;
        };
        // One that is open shows all that it did already.
        if !self.is_subagent(&block.id) || block.open == Some(true) {
            return;
        }
        let peek = !self.view().folds.is_peeked(&block.id.item);
        self.set_peek(block.id, peek);
    }

    /// Changes how many lines of output commands show, by one.
    pub(super) fn step_output_lines(&mut self, more: bool) -> Option<Effect> {
        let lines = self.loaded.config.conversation.output_lines;
        // With none, there would be no output at all, which is another setting's to say.
        let next = match more {
            true => (lines < MOST_OUTPUT_LINES).then(|| lines + 1),
            false => (lines > 1).then(|| lines - 1),
        };
        self.inform(format!(
            "{} of output",
            counted(next.unwrap_or(lines).into(), "line")
        ));
        let next = next?;
        let setting = ["conversation", "output_lines"];
        Some(Effect::Configure {
            base: None,
            edits: vec![Edit::set(setting, i64::from(next))],
        })
    }

    fn set_peek(&mut self, block: BlockId, peek: bool) {
        let row = self.row_of(&block).unwrap_or(0);
        self.keep_open();
        if let Some(thread) = &mut self.thread {
            thread.reading_mut().folds.set_peek(&block.item, peek);
        }
        self.keep(&[(block.clone(), row)]);
        self.set_cursor(Some(block));
    }

    /// Whether the block is a Subagent's.
    pub(super) fn is_subagent(&self, block: &BlockId) -> bool {
        let item = self.view().items.get(&block.item);
        block.level == Level::Item
            && item.is_some_and(|item| matches!(item.kind, ItemKind::SubagentStarted { .. }))
    }

    /// Folds what the cursor is in: the block that has it, or else the innermost open one around.
    pub(super) fn fold_around_cursor(&mut self) {
        let Some(mut block) = self.block_at_cursor() else {
            return;
        };
        if self.view().folds.is_peeked(&block.id.item) && self.is_subagent(&block.id) {
            return self.set_peek(block.id, false);
        }
        if block.open == Some(true) {
            self.set_open(block.id, false);
        } else if let Some(outer) = block.around.pop() {
            self.set_open(outer, false);
        }
    }

    /// Opens or folds a block, which gets the cursor and stays on its row of the screen.
    fn set_open(&mut self, block: BlockId, open: bool) {
        // It may start above the screen.
        let row = self.row_of(&block).unwrap_or(0);
        let inside = conversation::inside(&self.view(), &block);
        // What it is in stays open, even if it was only open for this block.
        self.keep_open();
        if let Some(thread) = &mut self.thread {
            thread.reading_mut().folds.set(&block, &inside, open);
        }
        self.keep(&[(block.clone(), row)]);
        self.set_cursor(Some(block));
    }

    /// Makes a change to what the conversation shows, which stays where it is if the user is reading
    /// back.
    pub(super) fn in_place(&mut self, change: impl FnOnce(&mut Self)) {
        if self.view().folds.held.is_none() {
            change(self);
            return self.keep_open();
        }
        let rows = self.rows_on_screen();
        change(self);
        self.keep_open();
        self.keep(&rows);
        self.hold();
    }

    /// The blocks on the screen and the row of each, from the one to go by to stay in place.
    fn rows_on_screen(&self) -> Vec<(BlockId, isize)> {
        let screen = self.screen();
        let shown = screen.blocks.iter().rev().filter(|it| screen.shows(it));
        let rows = shown.map(|block| (block.id.clone(), screen.row_of(block)));
        // What starts above the screen may change there.
        let (starts_here, starts_above): (Vec<_>, Vec<_>) = rows.partition(|(_, row)| *row >= 0);
        [starts_here, starts_above].concat()
    }

    /// Notes which blocks are open, so that they stay open when what is in them changes.
    pub(super) fn keep_open(&mut self) {
        if !self.view().folds.has_open() {
            return;
        }
        let open = conversation::open_blocks(&self.view());
        if let Some(thread) = &mut self.thread {
            thread.reading_mut().folds.keep_open(open);
        }
    }

    /// Scrolls to where the first of these blocks that is still there has the row it had.
    pub(super) fn keep(&mut self, rows: &[(BlockId, isize)]) {
        let size = self.conversation_size();
        let view = self.view();
        let mut starts = rows.iter().filter_map(|(block, row)| {
            let start = conversation::start_of(&view, size, block)?;
            Some(start.saturating_add_signed(*row))
        });
        if let Some(top) = starts.next() {
            self.scroll_to(top.saturating_sub(size.height.into()));
        }
    }

    /// Holds what is on the screen in its form while the user reads back, with what they have opened
    /// or scrolled to since, and lets go of it once they are at the end again.
    pub(super) fn hold_or_let_go(&mut self) {
        let view = self.view();
        if view.scroll > 0 && view.folds.held.is_none() {
            // All of a held thought shows, also what was still to come.
            let rows = self.rows_on_screen();
            self.hold();
            self.keep(&rows);
        } else if view.scroll > 0 {
            self.hold();
        } else if let Some(thread) = &mut self.thread {
            thread.reading_mut().folds.held = None;
        }
    }

    fn hold(&mut self) {
        let (items, turns) = conversation::unfinished(&self.view());
        if let Some(thread) = &mut self.thread {
            let folds = &mut thread.reading_mut().folds;
            // What was held before the user last got back to the end is let go.
            if folds.held.is_none() {
                folds.held_turns.clear();
            }
            folds.held.get_or_insert_default().extend(items);
            folds.held_turns.extend(turns);
        }
    }
}

enum ImageScope<'a> {
    Item(&'a ItemId),
    Turn(&'a stead_protocol::thread_log::TurnId),
    All,
}

fn assistant_text(item: &stead_protocol::thread_log::Item) -> Option<&str> {
    match &item.kind {
        ItemKind::AssistantMessage { text } => Some(text),
        _ => None,
    }
}

fn collect_image_effects(
    text: &str,
    cwd: &str,
    cached: &std::collections::BTreeMap<std::path::PathBuf, crate::opener::LocalImage>,
    reprobe: bool,
    seen: &mut std::collections::BTreeSet<std::path::PathBuf>,
    effects: &mut Vec<Effect>,
) {
    if !text.contains("![") {
        return;
    }
    for image in markdown::local_images(text) {
        if let Some(path) = resolve_local_image_path(cwd, &image.dest)
            && (reprobe || !cached.contains_key(&path))
            && seen.insert(path.clone())
        {
            effects.push(Effect::InspectImage(path));
        }
    }
}
