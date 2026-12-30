//! Find-in-Thread: what is typed after `/`, its matches in what the View has loaded, and going to
//! them. Matches that are further back than that are loaded as the user steps up to them.

use std::cell::RefCell;
use std::collections::HashMap;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use stead_protocol::thread_log::{ItemId, ItemKind, SubagentId};

use super::{App, Effect};
use crate::keymap::Action;
use crate::render::conversation::{self, Match};
use crate::render::folding::BlockId;

/// How many folded blocks one match can be in, which no log comes near to.
const DEEPEST: usize = 64;

/// What is being looked for.
#[derive(Debug, Default)]
pub(crate) struct Find {
    pub(crate) query: String,
    /// Whether it is still being typed.
    pub(crate) typing: bool,
    /// The match that was gone to: the item, and which of the matches in it.
    pub(crate) at: Option<(ItemId, usize)>,
    /// The block that has that match, and which of the block's matches it is.
    pub(crate) current: Option<(BlockId, usize)>,
    /// Whether an older match is being looked for in what is still to load.
    pub(super) seeking: bool,
    /// How many matches each item has, at the width that they were counted at. Counting draws the
    /// item, so it is done once.
    pub(crate) counted: RefCell<HashMap<ItemId, (u16, usize)>>,
}

impl Find {
    /// Where among `matches` the one that was gone to is.
    pub(crate) fn place_in(&self, matches: &[(ItemId, usize)]) -> Option<usize> {
        let at = self.at.as_ref()?;
        matches.iter().position(|it| it == at)
    }
}

impl App {
    fn find(&mut self) -> Option<&mut Find> {
        self.thread.as_mut()?.reading_mut().find.as_mut()
    }

    pub(super) fn is_typing_find(&self) -> bool {
        // Not from the view, which asks this to say where the keys go.
        let find = self.thread.as_ref().map(|thread| &thread.reading().find);
        find.and_then(Option::as_ref)
            .is_some_and(|find| find.typing)
    }

    pub(super) fn start_find(&mut self) {
        if let Some(thread) = &mut self.thread {
            thread.reading_mut().find = Some(Find {
                typing: true,
                ..Find::default()
            });
        }
    }

    fn end_find_typing(&mut self) {
        if let Some(find) = self.find() {
            find.typing = false;
        }
    }

    /// Takes the search away. What it opened stays open.
    pub(super) fn close_find(&mut self) {
        if let Some(thread) = &mut self.thread {
            thread.reading_mut().find = None;
        }
    }

    /// Changes what is being looked for.
    pub(super) fn write_find(&mut self, write: impl FnOnce(&mut String)) {
        if let Some(find) = self.find() {
            write(&mut find.query);
            // Another query has other matches, so none of them has been gone to.
            find.at = None;
            find.current = None;
            find.seeking = false;
            find.counted.get_mut().clear();
        }
    }

    /// Takes a key that is bound in popups while the query is being typed.
    pub(super) fn find_action(&mut self, action: Action) -> Vec<Effect> {
        match action {
            Action::Open if self.view().find.is_some_and(|find| find.query.is_empty()) => {
                self.close_find();
            }
            Action::Open => {
                self.end_find_typing();
                return self.step_find(true).into_iter().collect();
            }
            Action::Close => self.close_find(),
            // Up and Down.
            Action::SelectPrevious => return self.step_find(true).into_iter().collect(),
            Action::SelectNext => return self.step_find(false).into_iter().collect(),
            action => {
                self.end_find_typing();
                return self.act(action, None);
            }
        }
        Vec::new()
    }

    /// Takes a key that is neither bound nor text while the query is being typed.
    pub(super) fn find_key(&mut self, key: KeyEvent) {
        match (key.code, key.modifiers) {
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => self.close_find(),
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => self.write_find(String::clear),
            (KeyCode::Backspace, _) => self.write_find(|query| {
                query.pop();
            }),
            _ => {}
        }
    }

    /// Goes to the next match further up, or with `up` false further down, around the ends. From
    /// the oldest one that is loaded, up loads what may have more.
    pub(super) fn step_find(&mut self, up: bool) -> Option<Effect> {
        // Stepping on gives up a match that was still being looked for.
        self.find()?.seeking = false;
        let width = self.conversation_size().width;
        let view = self.view();
        let find = view.find.filter(|find| !find.query.is_empty())?;
        let matches = conversation::matches(&view, width, &find.query);
        let has_older = view.has_older;
        let at = find.place_in(&matches);
        let count = matches.len();
        let to = match at {
            Some(0) | None if up && has_older && (at.is_some() || count == 0) => {
                return self.seek();
            }
            None => count.checked_sub(1)?,
            Some(at) if up => (at + count - 1) % count,
            Some(at) => (at + 1) % count,
        };
        self.go_to_match(matches[to].clone());
        None
    }

    /// Loads older items to find the next match up in.
    fn seek(&mut self) -> Option<Effect> {
        let thread = self.thread.as_mut()?;
        let subscription = thread.subscription?;
        thread.reading_mut().find.as_mut()?.seeking = true;
        (!thread.older.loading).then(|| self.load_older(subscription))
    }

    /// Goes to the match that was looked for once a page has it, or loads the next one.
    pub(super) fn go_on_seeking(&mut self) -> Option<Effect> {
        let width = self.conversation_size().width;
        let view = self.view();
        let find = view.find.filter(|find| find.seeking)?;
        let matches = conversation::matches(&view, width, &find.query);
        let has_older = view.has_older;
        let at = find.place_in(&matches);
        let older = at.unwrap_or(matches.len()).checked_sub(1);
        match older {
            Some(older) => self.go_to_match(matches[older].clone()),
            None if has_older => return self.seek(),
            None => self.inform("No older match".to_owned()),
        }
        if let Some(find) = self.find() {
            find.seeking = false;
        }
        self.hold_or_let_go();
        None
    }

    /// Opens whatever hides the match, puts the cursor on its block and brings it on the screen.
    fn go_to_match(&mut self, at: (ItemId, usize)) {
        let Some(find) = self.find() else {
            return;
        };
        let query = find.query.clone();
        find.at = Some(at.clone());
        let (item, nth) = at;
        self.reveal_item(&item);
        let size = self.conversation_size();
        let found = conversation::match_of(&self.view(), size, &item, &query, nth);
        let Some(Match { placed, row, nth }) = found else {
            return;
        };
        if let Some(find) = self.find() {
            find.current = Some((placed.id.clone(), nth));
        }
        self.put_cursor_on(placed.id);
        self.bring_on_screen(placed.start.saturating_sub(row));
    }

    /// Marks `item` and its enclosing Subagents as found and unfolds any blocks hiding it.
    pub(super) fn reveal_item(&mut self, item: &ItemId) {
        let found = self.with_its_subagents(item);
        if let Some(thread) = &mut self.thread {
            thread.reading_mut().folds.found = found.into_iter().collect();
        }
        for _ in 0..DEEPEST {
            let Some((block, inside)) = conversation::hiding(&self.view(), item) else {
                break;
            };
            // What it is in stays open.
            self.keep_open();
            if let Some(thread) = &mut self.thread {
                thread.reading_mut().folds.set(&block, &inside, true);
            }
        }
    }

    /// `item`, and the items that started the Subagents it is in.
    pub(super) fn with_its_subagents(&self, item: &ItemId) -> Vec<ItemId> {
        let items = self.view().items;
        let start_of = |scope: &SubagentId| {
            items.as_slice().iter().find(|item| {
                matches!(&item.kind, ItemKind::SubagentStarted { subagent_id, .. }
                    if subagent_id == scope)
            })
        };
        let mut found = vec![item.clone()];
        let mut next = items.get(item);
        while let Some(start) = next.and_then(|item| item.scope.as_ref()).and_then(start_of)
            && !found.contains(&start.id)
        {
            found.push(start.id.clone());
            next = Some(start);
        }
        found
    }
}
