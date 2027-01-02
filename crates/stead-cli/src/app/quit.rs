//! Quitting, which works as in Claude Code (#52). `C-c` leaves INSERT, then interrupts the
//! running Turn or clears the composer, and then asks for a second press. `C-d` on an empty
//! composer asks too. Quitting only closes Views: Steady gets the unsent Drafts and nothing else, so
//! every Turn and Terminal goes on.

use super::{App, Effect, Exit, Focus, ThreadStatus, ViewState};
use crate::keymap::{Action, ComposerMode, Context};

/// What `C-c` does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CancelStep {
    LeaveInsert,
    Interrupt,
    ClearComposer,
    /// Stops the Background work of an idle Thread.
    StopBackgroundWork,
    /// It asks, and the next press quits.
    Quit,
}

impl ViewState<'_> {
    /// What `C-c` would do now, which the status line's hint follows.
    pub(crate) fn cancel_step(&self) -> CancelStep {
        if self.context == Context::Composer(ComposerMode::Insert) {
            CancelStep::LeaveInsert
        } else {
            self.cancel_step_past_insert()
        }
    }

    /// What `C-c` does once INSERT has been left.
    pub(crate) fn cancel_step_past_insert(&self) -> CancelStep {
        if self.status == ThreadStatus::Working {
            CancelStep::Interrupt
        } else if self.is_thread()
            && self.tab_id().is_none()
            && !self.is_question_locked()
            && !(self.composer.text().is_empty() && self.composer.attachments().is_empty())
        {
            CancelStep::ClearComposer
        } else if self.thread_to_stop().is_some() {
            CancelStep::StopBackgroundWork
        } else {
            CancelStep::Quit
        }
    }
}

impl App {
    /// `C-c`, where `asked` is the key that asked to be pressed again just before.
    pub(super) fn cancel(&mut self, asked: Option<Action>) -> Vec<Effect> {
        match self.view().cancel_step() {
            CancelStep::LeaveInsert => self.composer_mut().enter_normal(),
            CancelStep::Interrupt => return self.interrupt().into_iter().collect(),
            CancelStep::ClearComposer => {
                let composer = self.composer_mut();
                // Unlike what was sent, the text can be brought back with `u`, with the files of
                // its chips. Files without one stay until the next press.
                if composer.text().is_empty() {
                    composer.take_attachments();
                } else {
                    composer.replace("");
                }
            }
            CancelStep::StopBackgroundWork => return self.stop_all_work().into_iter().collect(),
            CancelStep::Quit => return self.confirm_quit(Action::Cancel, asked),
        }
        Vec::new()
    }

    /// `C-d`: it asks to quit on an empty composer, and otherwise deletes forward.
    pub(super) fn quit_if_empty(&mut self, asked: Option<Action>) -> Vec<Effect> {
        if self.shown_composer().text().is_empty() {
            return self.confirm_quit(Action::QuitIfEmpty, asked);
        }
        // Bound anywhere else, it has nothing to delete.
        if self.focus == Focus::Composer && !self.is_question_composer_locked() {
            self.composer_mut().delete();
        }
        Vec::new()
    }

    /// Takes the question back, if one is out, so that the next press asks again.
    pub(super) fn withdraw_quit_question(&mut self) {
        if self.quit_asked.take().is_some() {
            self.notice = None;
        }
    }

    /// Takes the question back once its key would do something else than quit, as when a Turn
    /// has started, or once the focus is elsewhere, where the key may not even be bound.
    pub(super) fn check_quit_question(&mut self) {
        let Some((action, asked_in)) = self.quit_asked else {
            return;
        };
        let still_quits = match action {
            Action::Cancel => self.view().cancel_step() == CancelStep::Quit,
            _ => self.shown_composer().text().is_empty(),
        };
        if !still_quits || self.context() != asked_in {
            self.withdraw_quit_question();
        }
    }

    /// Quits on the second press of the key for `action`, and asks for it on the first.
    fn confirm_quit(&mut self, action: Action, asked: Option<Action>) -> Vec<Effect> {
        if asked == Some(action) {
            return vec![Effect::Exit(Exit::Quit)];
        }
        let context = self.context();
        self.quit_asked = Some((action, context));
        if let Some(key) = self.loaded.keymap.key_for(context, action) {
            self.ask(format!("Press {key} again to quit"));
        }
        Vec::new()
    }
}
