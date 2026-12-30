//! Drafts: the unsent text of each Thread, which its composer here and Steady both have, so that
//! it is there on every Device and after a restart.
//!
//! A Thread's record says what Steady has. Text that differs from it is saved, and a change that
//! another Device made shows here unless the text has been changed here too. A Subagent View's
//! composer is no Thread's, so nothing saves it.

use std::time::Duration;

use ratatui::crossterm::event::KeyEvent;
use stead_protocol::request::{ErrorCode, RequestBody, RequestError};
use stead_protocol::thread_log::ThreadId;

use super::index::Index;
use super::{App, ConnectionState, Effect, Exit, Focus};
use crate::composer::{Composer, ComposerAction, KeyContext};
use crate::render;

/// How long after the last key the text is saved.
pub(super) const SAVE_AFTER: Duration = Duration::from_millis(500);

/// How far Steady is with saving a Thread's Draft.
#[derive(Debug, Default)]
pub(super) struct Saving {
    /// The texts it was asked to save whose records haven't come yet, in order.
    asked: Vec<String>,
    /// The last text, if it refused to save it.
    refused: Option<String>,
}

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

    /// What Steady has as a Thread's Draft once it has done all it was asked, if there is such a
    /// Thread.
    fn saved_draft(&self, id: &ThreadId) -> Option<&str> {
        let in_index = self.index.draft(id)?;
        let asked = self.saving.get(id).and_then(|it| it.asked.last());
        Some(asked.map_or(in_index, String::as_str))
    }

    /// Asks Steady to save the text that it doesn't have: the open Thread's once the user has
    /// stopped typing, emptied the composer or left it, and any other Thread's at once.
    /// `was_writing` is whether the user was in the composer before this input, whose `effects`
    /// the requests go in front of.
    pub(super) fn save_drafts(&mut self, was_writing: bool, effects: &mut Vec<Effect>) {
        if self.connection != ConnectionState::Connected {
            return;
        }
        let quits = |it: &Effect| matches!(it, Effect::Exit(Exit::Quit));
        let is_done = effects.iter().any(quits)
            || was_writing && !self.is_writing_draft()
            || self.composer.draft().is_empty()
            || self.since_typed >= SAVE_AFTER;
        let open = self.view().open_thread().cloned().filter(|_| is_done);
        let open = open.map(|id| (id, &self.composer));
        let others = self.composers.iter().map(|(id, it)| (id.clone(), it));
        let unsaved: Vec<_> = others
            .chain(open)
            .map(|(id, composer)| (id, composer.draft()))
            .filter(|(id, draft)| {
                let refused = self.saving.get(id).and_then(|it| it.refused.as_deref());
                self.saved_draft(id).is_some_and(|saved| saved != *draft) && refused != Some(draft)
            })
            .map(|(id, draft)| (id, draft.to_owned()))
            .collect();
        let requests = unsaved.into_iter().map(|(thread_id, draft)| {
            let saving = self.saving.entry(thread_id.clone()).or_default();
            saving.asked.push(draft.clone());
            saving.refused = None;
            Effect::Request(RequestBody::ThreadSetDraft {
                thread_id,
                text: Some(draft).filter(|draft| !draft.is_empty()),
            })
        });
        // Nothing after an exit is carried out.
        let requests: Vec<_> = requests.collect();
        effects.splice(..0, requests);
    }

    /// Takes it that Steady didn't save this text. It stays here, and isn't tried again until it
    /// changes.
    pub(super) fn draft_refused(&mut self, id: ThreadId, draft: String, error: RequestError) {
        let saving = self.saving.entry(id).or_default();
        if let Some(at) = saving.asked.iter().position(|asked| *asked == draft) {
            saving.asked.remove(at);
        }
        saving.refused = Some(draft);
        // The user hears of a Thread that is gone anyway, and can't help an older Steady.
        let is_expected = [ErrorCode::UnknownThread, ErrorCode::UnknownRequest];
        if !is_expected.contains(&error.code) {
            self.fail(format!("The Draft isn't saved: {}", error.message));
        }
    }

    /// Changes the record of a Thread, and takes the Draft that another Device has saved in it.
    pub(super) fn change_thread(&mut self, id: &ThreadId, change: impl FnOnce(&mut Index)) {
        let before = self.index.draft(id).unwrap_or_default().to_owned();
        change(&mut self.index);
        self.take_draft(id, &before);
    }

    /// Changes all records at once, as when `stead` has connected again.
    pub(super) fn change_threads(&mut self, change: impl FnOnce(&mut Self)) {
        let open = self.view().open_thread().cloned();
        let ids = self.composers.keys().cloned().chain(open);
        let before = ids.map(|id| {
            let draft = self.index.draft(&id).unwrap_or_default().to_owned();
            (id, draft)
        });
        let before: Vec<_> = before.collect();
        change(self);
        // The records have in them all that Steady has answered.
        for (id, saving) in &mut self.saving {
            let is_unanswered = |asked: &String| {
                self.unanswered.values().any(|body| {
                    matches!(body, RequestBody::ThreadSetDraft { thread_id, text }
                        if thread_id == id && text.as_deref().unwrap_or_default() == asked)
                })
            };
            saving.asked.retain(is_unanswered);
        }
        for (id, before) in before {
            self.take_draft(&id, &before);
        }
    }

    /// Takes the Draft of a Thread's record if another Device has changed it from `before`. Text
    /// that was changed here as well stays, and is saved over theirs.
    fn take_draft(&mut self, id: &ThreadId, before: &str) {
        let draft = match self.index.draft(id) {
            Some(draft) if draft != before => draft.to_owned(),
            _ => return,
        };
        // The records of what was saved from here come after the answers, and in order.
        if let Some(saving) = self.saving.get_mut(id) {
            let own = saving.asked.iter().position(|asked| *asked == draft);
            if let Some(at) = own {
                saving.asked.drain(..=at);
            }
            if own.is_some() || !saving.asked.is_empty() {
                return;
            }
        }
        let composer = if self.view().open_thread() == Some(id) {
            Some(&mut self.composer)
        } else {
            self.composers.get_mut(id)
        };
        if let Some(composer) = composer.filter(|it| it.draft() == before) {
            composer.replace(&draft);
        }
    }

    /// The composer that a Thread which isn't open was left with, or a new one with its Draft.
    pub(super) fn closed_composer(&mut self, id: &ThreadId) -> Composer {
        self.composers.remove(id).unwrap_or_else(|| {
            let draft = self.saved_draft(id).unwrap_or_default();
            Composer::with_text(self.loaded.keymap.preset(), draft)
        })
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
        let context = KeyContext {
            width,
            chips: &self.loaded.config.chips,
            history: &history.unwrap_or_default(),
        };
        let asked = composer.handle_key(key, &context);
        *self.composer_mut() = composer;
        // Sending and leaving are actions, which the keymap has the keys of.
        if asked == Some(ComposerAction::OlderMessages)
            && let Some(thread) = &mut self.thread
        {
            thread.recalling = thread.subagents.is_empty();
        }
    }
}
