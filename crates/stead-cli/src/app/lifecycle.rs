//! Fork, Rewind and "Edit from here", which take the open Thread's log somewhere else.
//!
//! "Edit from here" is a Rewind to before one of the user's messages, which then goes back into
//! the composer. Nothing that is written there is lost: the popup says so where the
//! message would replace it, and what was written after that stays beside the message.

use std::collections::{HashSet, VecDeque};

use stead_protocol::request::{ErrorCode, Outcome, RequestBody, ResponseBody, RewindMode};
use stead_protocol::thread::{BackgroundWorkKind, BackgroundWorkReport};
use stead_protocol::thread_log::{
    Attachment, Item, ItemId, ItemKind, StoredAttachment, ThreadId, TurnOutcome,
};

use super::conversation::BlockItems;
use super::index::Activity;
use super::subagent_view::RELAY;
use super::{App, Effect, Entry, Focus, Popup};
use crate::composer::Composer;
use crate::config::{ProjectKey, View};
use crate::keymap::{Action, Context};
use crate::render::folding::is_done;
use crate::text::{counted, one_line};

/// Choice inside the Close Thread dialog (`Archive` is preselected).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CloseAction {
    #[default]
    Archive,
    Delete,
}

impl CloseAction {
    /// Display order of choices in the Close Thread dialog.
    pub(crate) const ALL: [Self; 2] = [Self::Archive, Self::Delete];

    /// Label shown in the Close Thread dialog.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Archive => "Archive",
            Self::Delete => "Delete",
        }
    }

    /// Moves to the other choice, clamping at the ends.
    pub(crate) fn step(self, by: isize) -> Self {
        let at = Self::ALL
            .iter()
            .position(|choice| *choice == self)
            .unwrap_or(0);
        let next = at.saturating_add_signed(by).min(Self::ALL.len() - 1);
        Self::ALL[next]
    }
}

/// Live work that closing, archiving, or deleting a Thread would interrupt or stop.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CloseWarnings {
    pub(crate) turn_running: bool,
    pub(crate) waiting_on_user: bool,
    pub(crate) subagents: usize,
    pub(crate) background_shells: usize,
    pub(crate) background_monitors: usize,
    pub(crate) background_work_items: usize,
    pub(crate) terminal_programs: usize,
}

impl CloseWarnings {
    /// Whether nothing is currently running in the Thread.
    pub(crate) fn is_empty(&self) -> bool {
        !self.turn_running
            && !self.waiting_on_user
            && self.subagents == 0
            && self.background_shells == 0
            && self.background_monitors == 0
            && self.background_work_items == 0
            && self.terminal_programs == 0
    }

    /// Human-readable warning lines shown in the close/archive/delete dialogs.
    pub(crate) fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if self.turn_running {
            lines.push("A Turn is running.".to_owned());
        }
        if self.waiting_on_user {
            lines.push("A request is waiting for your answer.".to_owned());
        }
        for (count, noun) in [
            (self.subagents, "Subagent"),
            (self.background_shells, "background shell"),
            (self.background_monitors, "background monitor"),
            (self.background_work_items, "Background work item"),
            (self.terminal_programs, "Terminal program"),
        ] {
            if count > 0 {
                lines.push(running_warning(count, noun));
            }
        }
        lines
    }
}

fn running_warning(count: usize, noun: &str) -> String {
    let verb = if count == 1 { "is" } else { "are" };
    format!("{} {verb} running.", counted(count, noun))
}

/// Dialog opened by `A-x` on the conversation Pane or `D` in the sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CloseThreadDialog {
    pub(crate) thread_id: ThreadId,
    pub(crate) title: String,
    pub(crate) selected: CloseAction,
    pub(crate) warnings: CloseWarnings,
}

/// Plain confirmation popup when archiving a Thread with running work and
/// `confirm_destructive = true`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ArchiveConfirm {
    pub(crate) thread_id: ThreadId,
    pub(crate) title: String,
    pub(crate) warnings: CloseWarnings,
}

/// Mandatory second confirmation before permanently deleting a Thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeleteConfirm {
    pub(crate) thread_id: ThreadId,
    pub(crate) title: String,
    pub(crate) warnings: CloseWarnings,
    /// Directory of an unshared Worktree, when no other Thread uses it.
    pub(crate) worktree_path: Option<String>,
    /// Whether to also remove the unused Worktree on delete (defaults to `false`).
    pub(crate) remove_worktree: bool,
}

/// What a Rewind can take back, as the popup lists it.
pub(crate) const REWIND_MODES: [(RewindMode, &str); 2] = [
    (RewindMode::ConversationOnly, "Conversation only"),
    (RewindMode::FilesToo, "Files too"),
];

/// The question before a Rewind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rewinding {
    thread_id: ThreadId,
    /// The last item that the Thread keeps, or with `edit` the message that goes.
    target: ItemId,
    /// The message that goes back into the composer, for "Edit from here".
    pub(crate) edit: Option<Recalled>,
    /// The place in [`REWIND_MODES`] that is selected.
    pub(crate) at: usize,
    /// Why Steady didn't rewind, if it was asked before.
    pub(crate) refusal: Option<String>,
}

impl Rewinding {
    /// What asks Steady for this Rewind.
    fn request(&self, mode: RewindMode) -> RequestBody {
        let thread_id = self.thread_id.clone();
        let target = self.target.clone();
        match self.edit {
            Some(_) => RequestBody::ThreadRewindBefore {
                thread_id,
                item_id: target,
                mode,
            },
            None => RequestBody::ThreadRewind {
                thread_id,
                target_item_id: target,
                mode,
            },
        }
    }
}

/// A message that goes back into the composer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Recalled {
    text: String,
    attachments: Vec<StoredAttachment>,
    /// How many of its files Steady doesn't store, so they can't go out again.
    unstored: usize,
    /// What the composer had when the user was asked, which the message may replace.
    replaces: Option<(String, Vec<StoredAttachment>)>,
}

impl Recalled {
    /// Whether it takes the place of something that is written.
    pub(crate) fn replaces_something(&self) -> bool {
        self.replaces.is_some()
    }
}

/// What waits for Steady's answer.
#[derive(Debug, Default)]
pub(super) struct Lifecycle {
    /// The Rewinds that were asked for.
    rewinds: VecDeque<(RequestBody, Rewinding)>,
    /// What was typed as `/fork`, while older items load for a completed reply to fork from,
    /// and the Thread it was typed in.
    forking: Option<(ThreadId, String)>,
    /// The Fork that `/fork` asked for, with what was typed.
    typed_fork: Option<(RequestBody, String)>,
    /// The messages with files, whose files go back into the composer if Steady refuses them.
    sent: VecDeque<(RequestBody, Vec<StoredAttachment>)>,
    /// What the answer that was just taken asks for.
    effects: Vec<Effect>,
}

impl Lifecycle {
    /// Takes note of a message that goes out with these files.
    pub(super) fn sending(&mut self, body: &RequestBody, attachments: Vec<StoredAttachment>) {
        if !attachments.is_empty() {
            self.sent.push_back((body.clone(), attachments));
        }
    }
}

/// Takes out what was asked with this body.
fn take<T>(asked: &mut VecDeque<(RequestBody, T)>, body: &RequestBody) -> Option<T> {
    let at = asked.iter().position(|(sent, _)| sent == body)?;
    asked.remove(at).map(|(_, kept)| kept)
}

impl App {
    /// `f`: forks the Thread at the item under the cursor.
    pub(super) fn fork_at_cursor(&mut self) -> Vec<Effect> {
        let Some(item_id) = self.picked_item(Action::ForkThread) else {
            return Vec::new();
        };
        let body = self.fork_at(item_id);
        body.map(Effect::Request).into_iter().collect()
    }

    /// `/fork`: forks the Thread at its last completed reply. What was `typed` comes back if
    /// there is none, or if Steady refuses.
    pub(super) fn fork_last_reply(&mut self, typed: &str) -> Vec<Effect> {
        let Some(id) = self.thread.as_ref().map(|thread| thread.id.clone()) else {
            return Vec::new();
        };
        self.lifecycle.forking = Some((id, typed.to_owned()));
        self.go_on_forking()
    }

    /// Forks at the last completed reply for the `/fork` that waits, loading older items until
    /// one is here or there are none left.
    pub(super) fn go_on_forking(&mut self) -> Vec<Effect> {
        let Some((id, _)) = &self.lifecycle.forking else {
            return Vec::new();
        };
        let Some(thread) = self.thread.as_ref().filter(|thread| thread.id == *id) else {
            return Vec::new();
        };
        let reply = last_completed_reply(thread.items.as_slice());
        if reply.is_none() && (!thread.loaded || thread.older.possible) {
            let is_due = thread.loaded && !thread.older.loading;
            let subscription = thread.subscription.filter(|_| is_due);
            self.inform("Loading earlier replies to fork from".to_owned());
            let load = subscription.map(|subscription| self.load_older(subscription));
            return load.into_iter().collect();
        }
        let Some(body) = reply.and_then(|item_id| self.fork_at(item_id)) else {
            self.give_up_forking();
            self.inform("There is no completed reply to fork from yet".to_owned());
            return Vec::new();
        };
        let typed = self.lifecycle.forking.take();
        self.lifecycle.typed_fork = typed.map(|(_, typed)| (body.clone(), typed));
        vec![Effect::Request(body)]
    }

    /// Puts the `/fork` that waits for older items back in the composer.
    pub(super) fn give_up_forking(&mut self) {
        if let Some((id, typed)) = self.lifecycle.forking.take() {
            self.restore_in(id, &typed);
        }
    }

    fn fork_at(&self, item_id: ItemId) -> Option<RequestBody> {
        Some(RequestBody::ThreadFork {
            thread_id: self.thread.as_ref()?.id.clone(),
            item_id,
            title: None,
        })
    }

    /// Puts what was typed as a command back in a Thread's composer.
    pub(super) fn restore_in(&mut self, id: ThreadId, typed: &str) {
        let known = self.compute_known_chips_for(&id, false);
        let composer = self.composer_of(id);
        composer.restore(typed);
        composer.recognize_chips(&known, false);
    }

    /// The item that `action` is about: the last one of the block under the cursor. Where the
    /// conversation doesn't have the focus, as from the Command Palette, no item is picked yet, so
    /// it goes there and says how to.
    fn picked_item(&mut self, action: Action) -> Option<ItemId> {
        self.thread.as_ref()?;
        if self.focus != Focus::Conversation {
            self.set_focus(Focus::Conversation);
            let keymap = &self.loaded.keymap;
            if let Some(key) = keymap.key_for(Context::Conversation, action) {
                self.ask(format!("Move to an item, then press {key}"));
            }
            return None;
        }
        match self.block_items()? {
            BlockItems::Card => {
                self.inform("That is a pull request's card, not an item".to_owned());
                None
            }
            BlockItems::One(item) => Some(item),
            BlockItems::Many(items) => {
                let items_held = self.thread.as_ref()?.items.as_slice().iter().rev();
                let mut in_block =
                    items_held.filter(|item| is_kept(item) && items.contains(&item.id));
                in_block.next().map(|item| item.id.clone())
            }
        }
    }

    /// `r`: asks what to rewind, keeping the item under the cursor.
    pub(super) fn ask_rewind(&mut self) {
        let Some(target) = self.picked_item(Action::RewindThread) else {
            return;
        };
        self.open_rewind(target, None);
    }

    /// `e`: asks what to rewind, to before the user's message under the cursor.
    pub(super) fn edit_from_here(&mut self) {
        let Some(picked) = self.picked_item(Action::EditFromHere) else {
            return;
        };
        let Some(thread) = &self.thread else {
            return;
        };
        let message = thread.items.get(&picked);
        let owned = message.and_then(|message| match &message.kind {
            ItemKind::UserMessage {
                text,
                attachments,
                withdrawn: false,
                sender: None,
            } if is_kept(message) && !text.starts_with(RELAY) => Some((text.clone(), attachments)),
            _ => None,
        });
        let Some((text, attachments)) = owned else {
            self.inform("Edit from here is for your own messages".to_owned());
            return;
        };
        let stored: Vec<_> = attachments
            .iter()
            .filter_map(Attachment::stored)
            .cloned()
            .collect();
        let edit = Recalled {
            unstored: attachments.len() - stored.len(),
            text,
            attachments: stored,
            replaces: None,
        };
        self.open_rewind(picked, Some(edit));
    }

    fn open_rewind(&mut self, target: ItemId, mut edit: Option<Recalled>) {
        let Some(thread_id) = self.thread.as_ref().map(|thread| thread.id.clone()) else {
            return;
        };
        if let Some(edit) = &mut edit {
            edit.replaces = written(&self.composer);
        }
        self.open_popup(Popup::Rewind(Box::new(Rewinding {
            thread_id,
            target,
            edit,
            at: 0,
            refusal: None,
        })));
    }

    /// Asks Steady for the Rewind that was chosen in the popup.
    pub(super) fn confirm_rewind(&mut self) -> Vec<Effect> {
        let popup = self.popup.take();
        self.close_popup();
        let Some(Popup::Rewind(mut rewinding)) = popup else {
            return Vec::new();
        };
        let Some((mode, _)) = REWIND_MODES.get(rewinding.at) else {
            return Vec::new();
        };
        let body = rewinding.request(*mode);
        rewinding.refusal = None;
        self.lifecycle.rewinds.push_back((body.clone(), *rewinding));
        vec![Effect::Request(body)]
    }

    /// What the last answer that [`lifecycle_answered`](Self::lifecycle_answered) took asks for.
    pub(super) fn lifecycle_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.lifecycle.effects)
    }

    /// Takes Steady's answer to a Fork, a Rewind or a message with files. It gives the answer
    /// back if there is more to do with it.
    pub(super) fn lifecycle_answered(
        &mut self,
        body: &RequestBody,
        outcome: Outcome,
    ) -> Option<Outcome> {
        match body {
            RequestBody::ThreadSend { thread_id, .. }
            | RequestBody::ThreadInterruptAndSend { thread_id, .. } => {
                if let Some(attachments) = take(&mut self.lifecycle.sent, body)
                    && matches!(outcome, Outcome::Error(_))
                {
                    self.composer_of(thread_id.clone()).attach(attachments);
                }
                Some(outcome)
            }
            RequestBody::ThreadFork { thread_id, .. } => {
                let typed = self.lifecycle.typed_fork.take_if(|(sent, _)| sent == body);
                match outcome {
                    Outcome::Result(ResponseBody::ThreadForked { thread }) => {
                        let id = thread.id.clone();
                        let parent = self.index.thread(thread_id);
                        let parent = parent.and_then(|it| self.index.project_id(it));
                        let project = self.project_with(parent.map(str::to_owned));
                        self.index.created(*thread, Some(&project));
                        // It has the messages of the one it was forked from.
                        self.index.sent(&id);
                        if self.view().open_thread() == Some(thread_id) {
                            let view = self.view().view_of(&id);
                            self.lifecycle.effects = self.show(view);
                        } else {
                            self.inform("The Fork is in the sidebar".to_owned());
                        }
                    }
                    Outcome::Error(error) => {
                        if let Some((_, typed)) = typed {
                            self.restore_in(thread_id.clone(), &typed);
                        }
                        self.fail(error.message);
                    }
                    Outcome::Result(_) => {}
                }
                None
            }
            RequestBody::ThreadRewind { mode, .. }
            | RequestBody::ThreadRewindBefore { mode, .. } => {
                let rewinding = take(&mut self.lifecycle.rewinds, body);
                match outcome {
                    Outcome::Result(_) => {
                        self.inform(
                            match mode {
                                RewindMode::FilesToo => "Rewound the conversation and the files",
                                _ => "Rewound the conversation",
                            }
                            .to_owned(),
                        );
                        if let Some(Rewinding {
                            thread_id,
                            edit: Some(edit),
                            ..
                        }) = rewinding
                        {
                            self.put_back(thread_id, edit);
                        }
                    }
                    Outcome::Error(error) => {
                        // The other choice may still work.
                        if let Some(mut rewinding) = rewinding
                            && error.code != ErrorCode::UnknownThread
                            && self.popup.is_none()
                            && self.focus == Focus::Conversation
                            && self.view().open_thread() == Some(&rewinding.thread_id)
                        {
                            rewinding.at = 0;
                            rewinding.refusal = Some(error.message.clone());
                            self.open_popup(Popup::Rewind(Box::new(rewinding)));
                        }
                        self.fail(error.message);
                    }
                }
                None
            }
            _ => Some(outcome),
        }
    }

    /// Puts a message that was rewound back into its Thread's composer.
    fn put_back(&mut self, thread_id: ThreadId, edit: Recalled) {
        let known = self.compute_known_chips_for(&thread_id, false);
        let is_open = self.view().open_thread() == Some(&thread_id);
        let composer = self.composer_of(thread_id);
        let now = written(composer);
        // Only what the user knew would go may go.
        if now.is_none() || now == edit.replaces {
            composer.replace(&edit.text);
            composer.set_attachments(edit.attachments);
        } else {
            composer.restore(&edit.text);
            composer.attach(edit.attachments);
        }
        composer.recognize_chips(&known, false);
        if edit.unstored > 0 {
            let attachments = counted(edit.unstored, "attachment");
            let them = if edit.unstored == 1 { "it" } else { "them" };
            self.inform(format!(
                "{attachments} not put back: Steady doesn't store {them}"
            ));
        }
        if is_open && self.popup.is_none() {
            self.set_focus(Focus::Composer);
        }
    }

    /// The Thread acted on by lifecycle commands: the selected Thread row while the sidebar has
    /// the focus, otherwise the open Thread.
    pub(super) fn target_thread(&self) -> Option<ThreadId> {
        if self.focus == Focus::Sidebar {
            return match self.selected()? {
                Entry::View(View::Thread { thread_id, .. }) => Some(thread_id),
                _ => None,
            };
        }
        self.view().open_thread().cloned()
    }

    /// Computes live-work warnings for closing, archiving, or deleting `id`.
    pub(super) fn close_warnings(&self, id: &ThreadId) -> CloseWarnings {
        let Some(record) = self.index.thread(id) else {
            return CloseWarnings::default();
        };
        let (reported_subagents, background_shells, background_monitors, background_work_items) =
            match &record.background_work {
                BackgroundWorkReport::Reported { entries } => {
                    entries
                        .iter()
                        .fold(
                            (0, 0, 0, 0),
                            |(sub, shells, monitors, other), entry| match entry.kind {
                                BackgroundWorkKind::Subagent => (sub + 1, shells, monitors, other),
                                BackgroundWorkKind::Command => (sub, shells + 1, monitors, other),
                                BackgroundWorkKind::Monitor => (sub, shells, monitors + 1, other),
                                _ => (sub, shells, monitors, other + 1),
                            },
                        )
                }
                BackgroundWorkReport::NotReported => (0, 0, 0, 0),
            };
        let turn_running = self.view().activity(id, record) == Activity::Working;
        let waiting_on_user = record.state == Activity::WaitingOnUser;
        let log_subagents = self
            .thread
            .as_ref()
            .filter(|thread| thread.id == *id)
            .map_or(0, |open| {
                open.items
                    .as_slice()
                    .iter()
                    .filter(|item| {
                        matches!(item.kind, ItemKind::SubagentStarted { .. }) && !is_done(item)
                    })
                    .count()
            });
        CloseWarnings {
            turn_running,
            waiting_on_user,
            subagents: reported_subagents.max(log_subagents),
            background_shells,
            background_monitors,
            background_work_items,
            terminal_programs: self.index.running_terminals_of(id),
        }
    }

    /// Returns the open Thread's id, or informs the user when none is open.
    pub(super) fn require_open_thread(&mut self) -> Option<ThreadId> {
        let id = self.view().open_thread().cloned();
        if id.is_none() {
            self.inform("No Thread is open".to_owned());
        }
        id
    }

    /// Returns the target Thread's id, or informs the user when none is selected.
    pub(super) fn require_target_thread(&mut self) -> Option<ThreadId> {
        let id = self.target_thread();
        if id.is_none() {
            self.inform("No Thread is selected".to_owned());
        }
        id
    }

    /// Pins or unpins the target Thread.
    pub(super) fn pin_or_unpin_thread(&mut self) -> Vec<Effect> {
        let Some(thread_id) = self.require_target_thread() else {
            return Vec::new();
        };
        self.pin_or_unpin_for(thread_id)
    }

    /// Pins or unpins `thread_id`.
    pub(super) fn pin_or_unpin_for(&mut self, thread_id: ThreadId) -> Vec<Effect> {
        let pinned = self
            .index
            .thread(&thread_id)
            .is_some_and(|thread| thread.pinned);
        let body = if pinned {
            RequestBody::ThreadUnpin { thread_id }
        } else {
            RequestBody::ThreadPin { thread_id }
        };
        vec![Effect::Request(body)]
    }

    /// Requests regenerating the title of the target Thread.
    pub(super) fn regenerate_thread_title(&mut self) -> Vec<Effect> {
        let Some(thread_id) = self.require_target_thread() else {
            return Vec::new();
        };
        self.regenerate_title_for(thread_id)
    }

    /// Requests regenerating the title of `thread_id`.
    pub(super) fn regenerate_title_for(&mut self, thread_id: ThreadId) -> Vec<Effect> {
        vec![Effect::Request(RequestBody::ThreadRegenerateTitle {
            thread_id,
        })]
    }

    /// Copies the target Thread's id to the clipboard.
    pub(super) fn copy_target_thread_id(&mut self) -> Option<Effect> {
        let id = self.target_thread()?.to_string();
        self.inform("Copied the Thread id".to_owned());
        Some(Effect::Copy(id))
    }

    /// Archives or unarchives the target Thread (from sidebar `a`).
    pub(super) fn archive_or_unarchive_selected(&mut self) -> Vec<Effect> {
        let Some(thread_id) = self.require_target_thread() else {
            return Vec::new();
        };
        self.archive_or_unarchive_target(thread_id)
    }

    /// Archives `thread_id` (asking first when work is running and `confirm_destructive` is on),
    /// or unarchives it if already archived.
    pub(super) fn archive_or_unarchive_target(&mut self, thread_id: ThreadId) -> Vec<Effect> {
        let Some(thread) = self.index.thread(&thread_id) else {
            return Vec::new();
        };
        if thread.archived {
            return vec![Effect::Request(RequestBody::ThreadUnarchive { thread_id })];
        }
        let warnings = self.close_warnings(&thread_id);
        if !warnings.is_empty() && self.loaded.config.confirm_destructive {
            let title = one_line(thread.name());
            self.open_popup(Popup::ConfirmArchive(ArchiveConfirm {
                thread_id,
                title,
                warnings,
            }));
            return Vec::new();
        }
        vec![Effect::Request(RequestBody::ThreadArchive { thread_id })]
    }

    /// Opens the Archive/Delete close dialog for the target Thread (`D` in sidebar).
    pub(super) fn open_close_thread_dialog(&mut self) -> Vec<Effect> {
        let Some(thread_id) = self.require_target_thread() else {
            return Vec::new();
        };
        self.open_close_thread_dialog_for(thread_id)
    }

    /// Opens the Archive/Delete close dialog for `thread_id` (`Archive` preselected).
    pub(super) fn open_close_thread_dialog_for(&mut self, thread_id: ThreadId) -> Vec<Effect> {
        let Some(thread) = self.index.thread(&thread_id) else {
            return Vec::new();
        };
        let title = one_line(thread.name());
        let warnings = self.close_warnings(&thread_id);
        self.open_popup(Popup::CloseThread(CloseThreadDialog {
            thread_id,
            title,
            selected: CloseAction::Archive,
            warnings,
        }));
        Vec::new()
    }

    /// Opens the mandatory second confirmation before permanently deleting `thread_id`.
    pub(super) fn open_delete_confirm(&mut self, thread_id: ThreadId) {
        let Some(thread) = self.index.thread(&thread_id) else {
            return;
        };
        let title = one_line(thread.name());
        let warnings = self.close_warnings(&thread_id);
        let worktree_path = self.index.unshared_worktree(&thread_id).map(str::to_owned);
        self.open_popup(Popup::ConfirmDelete(DeleteConfirm {
            thread_id,
            title,
            warnings,
            worktree_path,
            remove_worktree: false,
        }));
    }

    /// Acts on `action` (`Archive` or `Delete`) in the Close Thread dialog.
    pub(super) fn confirm_close_thread(&mut self, action: CloseAction) -> Vec<Effect> {
        let Some(Popup::CloseThread(dialog)) = self.popup.take() else {
            return Vec::new();
        };
        self.close_popup();
        match action {
            CloseAction::Archive => vec![Effect::Request(RequestBody::ThreadArchive {
                thread_id: dialog.thread_id,
            })],
            CloseAction::Delete => {
                self.open_delete_confirm(dialog.thread_id);
                Vec::new()
            }
        }
    }

    /// Confirms archiving from `Popup::ConfirmArchive`.
    pub(super) fn confirm_archive_thread(&mut self) -> Vec<Effect> {
        let Some(Popup::ConfirmArchive(confirm)) = self.popup.take() else {
            return Vec::new();
        };
        self.close_popup();
        vec![Effect::Request(RequestBody::ThreadArchive {
            thread_id: confirm.thread_id,
        })]
    }

    /// Confirms permanent deletion from `Popup::ConfirmDelete`.
    pub(super) fn confirm_delete_thread(&mut self) -> Vec<Effect> {
        let Some(Popup::ConfirmDelete(confirm)) = self.popup.take() else {
            return Vec::new();
        };
        self.close_popup();
        vec![Effect::Request(RequestBody::ThreadDelete {
            thread_id: confirm.thread_id,
            remove_worktree: confirm.worktree_path.is_some() && confirm.remove_worktree,
        })]
    }

    /// Toggles the optional unused-Worktree removal checkbox inside `Popup::ConfirmDelete`.
    pub(super) fn toggle_delete_worktree(&mut self) {
        if let Some(Popup::ConfirmDelete(confirm)) = &mut self.popup
            && confirm.worktree_path.is_some()
        {
            confirm.remove_worktree = !confirm.remove_worktree;
            self.changed = true;
        }
    }

    /// Handles `ResponseBody::ThreadArchived`, navigating to All Projects when it was the open
    /// Project's last active Thread.
    pub(super) fn thread_archived(&mut self, thread_id: &ThreadId) -> Vec<Effect> {
        let project_id = self
            .index
            .thread(thread_id)
            .and_then(|thread| self.index.project_id(thread).map(str::to_owned));
        self.index.mark_archived(thread_id);
        if let Some(ProjectKey::One {
            project_id: open_project,
            ..
        }) = &self.project
            && project_id.as_deref() == Some(open_project.as_str())
            && !self
                .index
                .has_active_threads(open_project, &self.loaded.config.sidebar)
        {
            let effects = self.switch_to_all_projects();
            self.inform("Archived the Thread; switched to All Projects".to_owned());
            return effects;
        }
        self.inform("Archived the Thread".to_owned());
        Vec::new()
    }

    /// Handles `ResponseBody::ThreadDeleted`, suppressing the notice for silent workspace-switch
    /// Draft cleanups.
    pub(super) fn thread_deleted(&mut self, thread_id: &ThreadId) {
        if !self.take_replaced_draft(thread_id) {
            self.inform("Deleted the Thread".to_owned());
        }
    }
}

/// The last reply that the agent gave in a Turn that completed.
fn last_completed_reply(items: &[Item]) -> Option<ItemId> {
    // A Rewind to a reply takes back the end of its Turn, which did complete.
    let completed: HashSet<_> = items
        .iter()
        .filter(|item| item.scope.is_none())
        .filter(|item| {
            matches!(
                item.kind,
                ItemKind::TurnFinished {
                    outcome: TurnOutcome::Completed
                }
            )
        })
        .filter_map(|item| item.turn_id.as_ref())
        .collect();
    let mut replies = items.iter().rev().filter(|item| {
        is_kept(item)
            && matches!(item.kind, ItemKind::AssistantMessage { .. })
            && item
                .turn_id
                .as_ref()
                .is_some_and(|turn| completed.contains(turn))
    });
    replies.next().map(|item| item.id.clone())
}

/// Whether the item is the Thread's own, and no Rewind left it behind.
fn is_kept(item: &Item) -> bool {
    item.scope.is_none() && item.rewound_by.is_none()
}

/// What is written in a composer, if anything is.
fn written(composer: &Composer) -> Option<(String, Vec<StoredAttachment>)> {
    let is_empty = composer.draft().is_empty() && composer.attachments().is_empty();
    (!is_empty).then(|| {
        let text = composer.draft().to_owned();
        (text, composer.attachments().to_vec())
    })
}
