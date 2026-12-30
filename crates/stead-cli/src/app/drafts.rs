//! Drafts: the unsent text of each Thread, which its composer here and Steady both have, so that
//! it is there on every Device and after a restart.
//!
//! The index says what Steady has. Text that differs from it is saved, and a change that comes
//! from Steady shows here unless the text has been changed here too. A Subagent View's composer is
//! no Thread's, so nothing saves it.

use std::time::Duration;

use ratatui::crossterm::event::KeyEvent;
use stead_protocol::request::RequestBody;
use stead_protocol::thread_log::ThreadId;

use super::{App, ConnectionState, Effect, Exit, Focus};
use crate::composer::{Composer, ComposerAction};
use crate::render;

/// How long after the last key the text is saved.
pub(super) const SAVE_AFTER: Duration = Duration::from_millis(500);

impl App {
    /// Whether the keys go to the open Thread's own composer.
    pub(super) fn is_writing_draft(&self) -> bool {
        self.has_outer_focus
            && self.focus == Focus::Composer
            && self.popup.is_none()
            && self.copying.is_none()
            && !self.is_covered()
            && self.subagent_views() == 0
    }

    /// Asks Steady to save the text that it doesn't have: the open Thread's once the user has
    /// stopped typing, emptied the composer or left it, and any other Thread's at once.
    /// `was_writing` is whether the user was in the composer before this input, whose `effects`
    /// the requests go in front of.
    pub(super) fn save_drafts(&mut self, was_writing: bool, effects: &mut Vec<Effect>) {
        if self.connection != ConnectionState::Connected {
            return;
        }
        let quits = effects
            .iter()
            .any(|it| matches!(it, Effect::Exit(Exit::Quit)));
        let is_done = quits
            || was_writing && !self.is_writing_draft()
            || self.composer.text().is_empty()
            || self.since_typed >= SAVE_AFTER;
        let open = self.view().open_thread().cloned().filter(|_| is_done);
        let open = open.map(|id| (id, &self.composer));
        let others = self.composers.iter().map(|(id, it)| (id.clone(), it));
        let unsaved: Vec<_> = others
            .chain(open)
            .filter(|(id, composer)| {
                let saved = self.index.draft(id);
                saved.is_some_and(|saved| saved != composer.text())
            })
            .map(|(id, composer)| (id, composer.text().to_owned()))
            .collect();
        let requests = unsaved.into_iter().map(|(thread_id, text)| {
            self.index.set_draft(&thread_id, &text);
            Effect::Request(RequestBody::ThreadSetDraft {
                thread_id,
                text: Some(text).filter(|text| !text.is_empty()),
            })
        });
        // Nothing after an exit is carried out.
        let requests: Vec<_> = requests.collect();
        effects.splice(..0, requests);
    }

    /// Changes the index, and takes the Drafts that another Device has changed. Text that was
    /// changed here as well stays, and is saved over theirs.
    pub(super) fn change_index(&mut self, change: impl FnOnce(&mut Self)) {
        // The record that comes back for text that was saved here may be older than what was
        // typed since.
        let is_typing = self.since_typed < SAVE_AFTER;
        let open = self.view().open_thread().cloned().filter(|_| !is_typing);
        let is_being_saved = |id: &ThreadId| {
            let mut asked = self.unanswered.values();
            asked.any(
                |it| matches!(it, RequestBody::ThreadSetDraft { thread_id, .. } if thread_id == id),
            )
        };
        let saved: Vec<ThreadId> = open
            .into_iter()
            .chain(self.composers.keys().cloned())
            .filter(|id| {
                let composer = self.composers.get(id).unwrap_or(&self.composer);
                self.index.draft(id).unwrap_or_default() == composer.text() && !is_being_saved(id)
            })
            .collect();
        change(self);
        for id in saved {
            let Some(draft) = self.index.draft(&id) else {
                continue;
            };
            if self.composers.get(&id).is_some_and(|it| it.text() != draft) {
                // It is loaded when the Thread opens.
                self.composers.remove(&id);
            } else if self.view().open_thread() == Some(&id) && self.composer.text() != draft {
                let draft = draft.to_owned();
                self.composer.replace(&draft);
            }
        }
    }

    /// The composer of a Thread that is about to open.
    pub(super) fn load_draft(&mut self, id: &ThreadId) -> Composer {
        let draft = self.index.draft(id).unwrap_or_default();
        let preset = self.loaded.keymap.preset();
        let kept = self.composers.remove(id);
        kept.unwrap_or_else(|| Composer::with_text(preset, draft))
    }

    /// Keeps the composer of a Thread that is being left, unless Steady has all there is in it.
    pub(super) fn keep_draft(&mut self, id: ThreadId, composer: Composer) {
        let is_unsaved = self
            .index
            .draft(&id)
            .is_some_and(|it| it != composer.text());
        if is_unsaved || !composer.text().is_empty() {
            self.composers.insert(id, composer);
        }
    }

    /// Goes on to the older message that the user asked for with a key, once it is loaded, or
    /// loads further back.
    pub(super) fn go_on_recalling(&mut self) -> Option<Effect> {
        let thread = self.thread.as_mut().filter(|thread| thread.recalling)?;
        let messages = thread.sent_messages();
        if self.composer.recall_older(&messages) == Some(ComposerAction::OlderMessages)
            && thread.older.possible
        {
            let subscription = thread.subscription?;
            return (!thread.older.loading).then(|| self.load_older(subscription));
        }
        thread.recalling = false;
        None
    }

    /// Gives the composer that has the focus a key.
    pub(super) fn write_key(&mut self, key: KeyEvent) {
        let width = render::composer_text_width(&self.view(), self.size);
        let mut composer = std::mem::take(self.composer_mut());
        // Not every message to a Subagent is the user's, so there is nothing to recall there.
        let thread = self.thread.as_ref().filter(|it| it.subagents.is_empty());
        let history = thread.map(|thread| thread.sent_messages());
        let chips = &self.loaded.config.chips;
        let asked = composer.handle_key(key, width, chips, &history.unwrap_or_default());
        *self.composer_mut() = composer;
        // Sending and leaving are actions, which the keymap has the keys of.
        if asked == Some(ComposerAction::OlderMessages)
            && let Some(thread) = &mut self.thread
        {
            thread.recalling = thread.subagents.is_empty();
        }
    }
}
