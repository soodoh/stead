//! Drafts: the unsent text of each Thread, which its composer here and Steady both have, so that
//! it is there on every Device and after a restart.
//!
//! A Thread's record says what Steady has. Text that differs from it is saved, and a change that
//! another Device made shows here unless the text has been changed here too. A Subagent View's
//! composer is no Thread's, so nothing saves it.

use std::time::Duration;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use stead_protocol::request::{ErrorCode, RequestBody, RequestError};
use stead_protocol::thread_log::{ContentRef, StoredAttachment, ThreadId};

use super::index::Index;
use super::{App, ConnectionState, Effect, Exit, Focus};
use crate::composer::{Composer, ComposerAction, KeyContext};
use crate::render;

/// How long after the last key the text is saved.
pub(super) const SAVE_AFTER: Duration = Duration::from_millis(500);

/// How long after the answer the record of a text that was saved comes at the latest, if one does.
const RECORD_AFTER: Duration = Duration::from_millis(500);

/// How far Steady is with saving a Thread's Draft.
#[derive(Debug, Default)]
pub(super) struct Saving {
    /// The texts it was asked to save whose records haven't come yet, in order.
    asked: Vec<Asked>,
    /// How long ago Steady last said that it saved one of them.
    since_answer: Duration,
    /// The last text, if it refused to save it.
    refused: Option<String>,
    /// The files it was last asked to keep, while the record may not have them yet.
    filed: Option<Vec<ContentRef>>,
}

/// A text that Steady was asked to save.
#[derive(Debug)]
struct Asked {
    text: String,
    state: AskedState,
}

/// How far Steady is with one saved text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AskedState {
    /// Sent on this connection; Steady hasn't answered yet.
    Sent,
    /// Sent before the connection was lost; Steady will be asked again and may have saved it the
    /// first time.
    Retrying,
    /// Steady answered that it saved it; its record is still expected.
    Answered,
    /// Steady answered, but no record may come: either it was retried after a disconnect, or it
    /// matched the record behind another uncertain save.
    Uncertain,
}

impl Asked {
    /// Whether Steady has answered that it saved the text.
    fn is_answered(&self) -> bool {
        matches!(self.state, AskedState::Answered | AskedState::Uncertain)
    }

    /// Whether the record of the text may be waited for in vain.
    fn is_uncertain(&self) -> bool {
        self.state == AskedState::Uncertain
    }
}

impl Saving {
    /// The first text like this that Steady hasn't answered.
    fn unanswered(&self, text: &str) -> Option<usize> {
        let mut asked = self.asked.iter();
        asked.position(|it| !it.is_answered() && it.text == text)
    }

    /// Forgets leading answered texts that already match the record's `draft`, since no change
    /// comes of saving them. An answered match behind an uncertain prefix is marked uncertain
    /// instead, so freshly applied retried saves still match their changes while deduped saves and
    /// follow-up no-ops settle together after [`RECORD_AFTER`].
    fn forget_unchanged(&mut self, draft: &str) {
        let same = self
            .asked
            .iter()
            .take_while(|it| it.is_answered() && it.text == draft)
            .count();
        self.asked.drain(..same);
        for asked in &mut self.asked {
            match asked.state {
                AskedState::Sent | AskedState::Retrying => break,
                AskedState::Uncertain => {}
                AskedState::Answered if asked.text == draft => {
                    asked.state = AskedState::Uncertain;
                    self.since_answer = Duration::ZERO;
                }
                AskedState::Answered => break,
            }
        }
    }

    /// Gives up on the records of these texts if they may all be waited for in vain. Returns the
    /// last one, which is in the composer unless it was changed since.
    fn give_up(&mut self) -> Option<String> {
        let is_vain = self.asked.iter().all(Asked::is_uncertain);
        let last = self.asked.last().filter(|_| is_vain)?.text.clone();
        self.asked.clear();
        Some(last)
    }
}

impl App {
    /// Whether the keys go to the open Thread's own composer.
    pub(super) fn is_writing_draft(&self) -> bool {
        self.focus_tracker.is_focused()
            && self.focus == Focus::Composer
            && self.popup.is_none()
            && self.copying.is_none()
            && !self.is_covered()
            && self.subagent_views() == 0
            && !self.is_editing_pending()
            && !self.is_answering_question()
    }

    /// What Steady has as a Thread's Draft once it has done all it was asked, if there is such a
    /// Thread.
    fn saved_draft(&self, id: &ThreadId) -> Option<&str> {
        let in_index = self.index.draft(id)?;
        let asked = self.saving.get(id).and_then(|it| it.asked.last());
        Some(asked.map_or(in_index, |it| &it.text))
    }

    /// The files that Steady has for a Thread once it has done all it was asked.
    fn saved_files(&self, id: &ThreadId) -> Vec<ContentRef> {
        let asked = self.saving.get(id).and_then(|it| it.filed.clone());
        asked.unwrap_or_else(|| refs(self.index.draft_attachments(id)))
    }

    /// Asks Steady to save the text and the files that it doesn't have: the open Thread's once
    /// the user has stopped typing, emptied the composer or left it, and any other Thread's at
    /// once. `was_writing` is whether the user was in the composer before this input, whose
    /// `effects` the requests go in front of.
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
            .map(|(id, composer)| (id, composer.draft(), refs(&composer.draft_attachments())))
            .filter(|(id, draft, files)| {
                let refused = self.saving.get(id).and_then(|it| it.refused.as_deref());
                self.saved_draft(id)
                    .is_some_and(|saved| saved != *draft || self.saved_files(id) != *files)
                    && refused != Some(draft)
            })
            .map(|(id, draft, files)| {
                // Without any, Steady keeps what it has, unless there is no text either.
                let has_files = !files.is_empty() || !self.saved_files(&id).is_empty();
                (id, draft.to_owned(), has_files.then_some(files))
            })
            .collect();
        let requests = unsaved.into_iter().map(|(thread_id, draft, attachments)| {
            let saving = self.saving.entry(thread_id.clone()).or_default();
            if let Some(files) = &attachments {
                saving.filed = Some(files.clone());
            }
            saving.asked.push(Asked {
                text: draft.clone(),
                state: AskedState::Sent,
            });
            saving.refused = None;
            Effect::Request(RequestBody::ThreadSetDraft {
                thread_id,
                text: Some(draft).filter(|draft| !draft.is_empty()),
                attachments,
            })
        });
        // Nothing after an exit is carried out.
        let requests: Vec<_> = requests.collect();
        effects.splice(..0, requests);
    }

    /// Takes it that Steady saved this text.
    pub(super) fn draft_saved(&mut self, id: &ThreadId, text: &str) {
        let Some(saving) = self.saving.get_mut(id) else {
            return;
        };
        let Some(at) = saving.unanswered(text) else {
            return;
        };
        saving.asked[at].state = match saving.asked[at].state {
            AskedState::Retrying => AskedState::Uncertain,
            AskedState::Sent | AskedState::Answered | AskedState::Uncertain => AskedState::Answered,
        };
        saving.since_answer = Duration::ZERO;
        saving.forget_unchanged(self.index.draft(id).unwrap_or_default());
    }

    /// Lets time pass, after which the records that haven't come of texts that may have been saved
    /// before aren't waited for any more: the ones there are count.
    pub(super) fn tick_drafts(&mut self, passed: Duration) {
        if self.connection != ConnectionState::Connected {
            return;
        }
        let mut late = Vec::new();
        for (id, saving) in &mut self.saving {
            saving.since_answer = saving.since_answer.saturating_add(passed);
            if saving.since_answer >= RECORD_AFTER
                && let Some(last) = saving.give_up()
            {
                late.push((id.clone(), last));
            }
        }
        for (id, last) in late {
            self.show_draft(&id, &last);
        }
    }

    /// Takes note that the connection is lost, after which Steady is asked again for everything it
    /// hasn't answered.
    pub(super) fn drafts_cut_off(&mut self) {
        for saving in self.saving.values_mut() {
            saving.since_answer = Duration::ZERO;
            for asked in &mut saving.asked {
                if asked.state == AskedState::Sent {
                    asked.state = AskedState::Retrying;
                }
            }
        }
    }

    /// Takes it that Steady didn't save this text. It stays here, and isn't tried again until it
    /// changes.
    pub(super) fn draft_refused(&mut self, id: ThreadId, draft: String, error: RequestError) {
        let saving = self.saving.entry(id.clone()).or_default();
        if let Some(at) = saving.unanswered(&draft) {
            saving.asked.remove(at);
            saving.forget_unchanged(self.index.draft(&id).unwrap_or_default());
        }
        saving.refused = Some(draft);
        saving.filed = None;
        // The user hears of a Thread that is gone anyway, and can't help an older Steady.
        let is_expected = [ErrorCode::UnknownThread, ErrorCode::UnknownRequest];
        if !is_expected.contains(&error.code) {
            self.fail(format!("The Draft isn't saved: {}", error.message));
        }
    }

    /// Changes the record of a Thread, and takes the Draft that another Device has saved in it.
    pub(super) fn change_thread(&mut self, id: &ThreadId, change: impl FnOnce(&mut Index)) {
        let before = self.index.draft(id).unwrap_or_default().to_owned();
        let files = refs(self.index.draft_attachments(id));
        let had_files = self.composer_has_files(id, &files);
        change(&mut self.index);
        self.take_draft(id, &before);
        self.take_files(id, &files, had_files);
    }

    /// Changes all records at once, as when `stead` has connected again.
    pub(super) fn change_threads(&mut self, change: impl FnOnce(&mut Self)) {
        let open = self.view().open_thread().cloned();
        let ids = self.composers.keys().cloned().chain(open);
        let before = ids.map(|id| {
            // The records that come have in them all that Steady has answered.
            let asked = self.saving.get(&id).map(|it| it.asked.iter());
            let answered = asked.and_then(|mut it| it.rfind(|it| it.is_answered()));
            let draft = match answered {
                Some(asked) => &asked.text,
                None => self.index.draft(&id).unwrap_or_default(),
            };
            let draft = draft.to_owned();
            // Likewise the files that all of its answers were about.
            let saving = self.saving.get(&id);
            let answered = saving.filter(|it| it.asked.iter().all(Asked::is_answered));
            let filed = answered.and_then(|it| it.filed.clone());
            let files = filed.unwrap_or_else(|| refs(self.index.draft_attachments(&id)));
            let had_files = self.composer_has_files(&id, &files);
            (id, draft, files, had_files)
        });
        let before: Vec<_> = before.collect();
        change(self);
        for saving in self.saving.values_mut() {
            saving.asked.retain(|it| !it.is_answered());
            // The records that came have the files of what was answered.
            if saving.asked.is_empty() {
                saving.filed = None;
            }
        }
        for (id, before, files, had_files) in before {
            self.take_draft(&id, &before);
            self.take_files(&id, &files, had_files);
        }
    }

    /// Whether the composer of a Thread has these files, and no others, go out with its Draft.
    fn composer_has_files(&self, id: &ThreadId, files: &[ContentRef]) -> bool {
        let composer = if self.view().open_thread() == Some(id) {
            Some(&self.composer)
        } else {
            self.composers.get(id)
        };
        composer.is_some_and(|it| refs(&it.draft_attachments()) == files)
    }

    /// Takes the files of a Thread's record if another Device has changed them from `before`,
    /// which the composer had as `had_files` says.
    fn take_files(&mut self, id: &ThreadId, before: &[ContentRef], had_files: bool) {
        let now = self.index.draft_attachments(id).to_vec();
        if refs(&now) == before {
            return;
        }
        if let Some(saving) = self.saving.get_mut(id)
            && let Some(filed) = &saving.filed
        {
            // The record of what was asked from here is here now, or was before this one, or is
            // still to come.
            let is_new = filed.as_slice() != before;
            if *filed == refs(&now) {
                saving.filed = None;
                return;
            }
            if is_new {
                return;
            }
            saving.filed = None;
        }
        let composer = if self.view().open_thread() == Some(id) {
            Some(&mut self.composer)
        } else {
            self.composers.get_mut(id)
        };
        if let Some(composer) = composer.filter(|it| had_files && it.uploading().is_none()) {
            composer.set_attachments(now);
            self.changed = true;
        }
    }

    /// Takes the Draft of a Thread's record if another Device has changed it from `before`.
    fn take_draft(&mut self, id: &ThreadId, before: &str) {
        let draft = match self.index.draft(id) {
            Some(draft) if draft != before => draft,
            _ => return,
        };
        // The records of what was saved from here come after the answers, and in order.
        if let Some(saving) = self.saving.get_mut(id) {
            let limit = saving
                .asked
                .iter()
                .take_while(|it| it.is_uncertain())
                .count();
            let end = (limit + 1).min(saving.asked.len());
            if let Some(own) = saving.asked[..end]
                .iter()
                .position(|it| it.is_answered() && it.text == draft)
            {
                // Only drain when the head itself matches; behind an uncertain prefix, keep earlier
                // entries intact so queued records still match in order, and mark an answered match
                // uncertain so a deduped prefix plus follow-up save still settle together.
                if own == 0 {
                    saving.asked.remove(0);
                } else if saving.asked[own].state == AskedState::Answered {
                    saving.asked[own].state = AskedState::Uncertain;
                }
                saving.since_answer = Duration::ZERO;
                saving.forget_unchanged(draft);
                return;
            }
            if !saving.asked.is_empty() {
                return;
            }
        }
        self.show_draft(id, before);
    }

    /// Puts the Draft of a Thread's record in its composer, if that still has the one `before` it.
    /// Text that was changed here stays, and is saved over it.
    fn show_draft(&mut self, id: &ThreadId, before: &str) {
        let Some(draft) = self.index.draft(id).filter(|draft| *draft != before) else {
            return;
        };
        let draft = draft.to_owned();
        let known = self.compute_known_chips_for(id, false);
        let composer = if self.view().open_thread() == Some(id) {
            Some(&mut self.composer)
        } else {
            self.composers.get_mut(id)
        };
        // A file that is on its way is a change here, whose chip another text would take.
        let unchanged = |it: &&mut Composer| it.draft() == before && it.uploading().is_none();
        if let Some(composer) = composer.filter(unchanged) {
            // The files stay until the record says otherwise.
            let files = composer.draft_attachments();
            composer.replace(&draft);
            composer.set_attachments(files);
            composer.recognize_chips(&known, false);
            self.changed = true;
        }
    }

    /// The composer that a Thread which isn't open was left with, or a new one with its Draft.
    pub(super) fn closed_composer(&mut self, id: &ThreadId) -> Composer {
        self.composers.remove(id).unwrap_or_else(|| {
            let draft = self.saved_draft(id).unwrap_or_default();
            let mut composer = Composer::with_text(self.loaded.keymap.preset(), draft);
            composer.set_attachments(self.index.draft_attachments(id).to_vec());
            composer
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
        let known = self.popover.known.clone();
        if self.composer.is_recalled() {
            self.composer.recognize_chips(&known, false);
        }
        thread.recalling = false;
        None
    }

    /// Gives the composer that has the focus a key.
    pub(super) fn write_key(&mut self, key: KeyEvent) {
        if self.is_question_composer_locked() {
            return;
        }
        let width = render::composer_text_width(&self.view(), self.size);
        let known = self.popover.known.clone();
        let was_recalled = self.shown_composer().is_recalled();
        let mut composer = std::mem::take(self.composer_mut());
        let is_space = (key.code, key.modifiers) == (KeyCode::Char(' '), KeyModifiers::NONE);
        let chip = is_space.then(|| composer.chipify_before_cursor(&known));
        // Not every message to a Subagent is the user's, so there is nothing to recall there. In the
        // edit of a Pending message or a docked question, it would take that one's place.
        let recalls = self.subagent_views() == 0
            && !self.is_editing_pending()
            && !self.is_answering_question();
        let thread = self.thread.as_ref().filter(|_| recalls);
        let history = thread.map(|thread| thread.sent_messages());
        let context = KeyContext {
            width,
            chips: &self.loaded.config.chips,
            history: &history.unwrap_or_default(),
        };
        let asked = composer.handle_key(key, &context);
        if composer.is_recalled() && (!was_recalled || asked.is_none()) {
            composer.recognize_chips(&known, false);
        }
        *self.composer_mut() = composer;
        self.attach_typed(chip.flatten());
        self.after_question_composer_edit();
        // Sending and leaving are actions, which the keymap has the keys of.
        if asked == Some(ComposerAction::OlderMessages)
            && let Some(thread) = &mut self.thread
        {
            thread.recalling = recalls;
        }
    }
}

/// What names these files in a request.
pub(super) fn refs(files: &[StoredAttachment]) -> Vec<ContentRef> {
    files.iter().map(|file| file.content_ref.clone()).collect()
}
