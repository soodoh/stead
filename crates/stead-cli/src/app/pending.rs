//! The open Thread's Pending messages: the ones that its agent hasn't read yet, and what the user
//! can still do with them.
//!
//! One is either in the Thread's queue at Steady, whose record says so, or it was sent and is in
//! the Thread log without a Turn. A message keeps its id when it goes from the one to the other.
//!
//! A queued message is changed in the queue. A sent one is taken back first, where the Harness can
//! do that, and sent again. Whether it was in time only Steady can say, so what is to become of the
//! message then [waits for the answer](Withdrawal). An edit has a composer of its own, so that the
//! Draft stays as it is.

use std::collections::HashSet;
use std::time::Duration;

use stead_protocol::request::{
    ErrorCode, FollowUp, Outcome, RequestBody, ResponseBody, WithdrawalOutcome,
};
use stead_protocol::thread::{QueuedMessage, ThreadQueue};
use stead_protocol::thread_log::{
    Attachment, ContentRef, Item, ItemId, ItemKind, Origin, StoredAttachment, ThreadId, TurnId,
};

use super::{App, Effect, Focus, ThreadStatus, ViewState};
use crate::composer::Composer;
use crate::keymap::{Action, Context};

/// What the Harness's live capabilities say of messages to a running Turn, by their names in
/// `stead-harness`.
const STEER: &str = "steer";
const TAKES_BACK: &str = "withdraw_steer";
const REPORTS_READ: &str = "reports_steer_read";

/// How long a row says that the agent had read its message before it could be taken back.
const TOO_LATE_TIME: Duration = Duration::from_secs(5);

/// A message that the agent hasn't read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingMessage {
    pub(crate) id: ItemId,
    pub(crate) text: String,
    /// Its files that Steady stores.
    pub(crate) attachments: Vec<StoredAttachment>,
    pub(crate) state: PendingState,
}

/// Where a Pending message has got to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingState {
    /// The Harness has it, or is about to get it.
    Sent,
    /// Steady holds it.
    Queued,
    /// The user is editing it.
    Editing,
    /// The agent had read it before it could be taken back, so it isn't pending any more.
    AlreadyRead,
}

/// What the user does with the open Thread's Pending messages, and what Steady hasn't answered yet
/// of what was asked about any Thread's.
#[derive(Debug, Default)]
pub(crate) struct PendingMessages {
    /// The one that has the focus.
    selected: Option<Selected>,
    edit: Option<Editing>,
    too_late: Option<TooLate>,
    withdrawals: Vec<Withdrawal>,
    /// The edits of queued messages that Steady hasn't answered.
    saving: Vec<(RequestBody, Written)>,
    /// The messages that go the other way than Steady's settings say, which it was asked for.
    undecided: Vec<(ThreadId, Written)>,
}

#[derive(Clone, Debug)]
struct Selected {
    id: ItemId,
    /// What it says, by which it is found again under a new id: a Stop puts a sent message back in
    /// the queue under one.
    text: String,
    /// Its place among the others.
    at: usize,
}

/// The edit of a Pending message.
#[derive(Debug)]
struct Editing {
    id: ItemId,
    /// Its place among the others.
    at: usize,
    /// What it said before.
    original: Written,
    held: Held,
    composer: Composer,
    /// The text that the composer began with.
    began_with: String,
}

/// Where the message is that is being edited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Held {
    /// In the queue.
    Queue,
    /// Steady was asked to take it back.
    Asked,
    /// It was taken back, so only the edit has it.
    Here,
}

impl Editing {
    /// Brings back what the message said if nothing is left of it, which cancels it only once that
    /// is saved.
    fn restore_if_blank(&mut self) {
        if self.composer.text().trim().is_empty() {
            self.composer.replace(&self.original.text);
            self.began_with = self.composer.text().to_owned();
            let attachments = self.original.attachments.clone();
            self.composer.set_attachments(attachments);
        }
    }

    fn is_changed(&self) -> bool {
        self.composer.text() != self.began_with
            || refs(self.composer.attachments()) != refs(&self.original.attachments)
    }
}

/// A text with its files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Written {
    text: String,
    attachments: Vec<StoredAttachment>,
}

/// A message that the agent had read before it could be taken back.
#[derive(Clone, Debug)]
struct TooLate {
    message: PendingMessage,
    time_left: Duration,
}

/// A message that Steady was asked to take back.
#[derive(Debug)]
struct Withdrawal {
    thread_id: ThreadId,
    id: ItemId,
    original: Written,
    then: Then,
}

/// What becomes of a message once it was taken back.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Then {
    /// It is being edited.
    Edit,
    /// It was edited, and goes out again like this.
    Send(Written),
    /// The user cancelled it.
    Cancel,
    /// Its text is in the Draft already.
    Nothing,
}

/// Which way a message goes that is sent the other way than usual.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OtherWay {
    /// Nothing runs, so there is only one way.
    Same,
    Queue,
    /// The Turn can't be steered, so it is interrupted.
    Interrupt,
    /// The opposite of what Steady's settings say, which it has to be asked for.
    Opposite,
}

impl ViewState<'_> {
    /// Whether the open Thread's Harness has this live capability.
    fn can(&self, capability: &str) -> bool {
        self.capabilities().iter().any(|it| it == capability)
    }

    fn capabilities(&self) -> &[String] {
        let thread = self.open_thread().and_then(|id| self.index.thread(id));
        thread.map_or(&[], |thread| &thread.capabilities)
    }

    /// Whether the Harness says when the agent has read a message.
    pub(crate) fn says_what_is_read(&self) -> bool {
        self.can(REPORTS_READ)
    }

    /// Whether a sent message may be taken back. Without a session that says what it can do, no
    /// Harness has the message yet, and Steady can give it back itself.
    pub(crate) fn can_take_back(&self) -> bool {
        self.can(TAKES_BACK) || self.capabilities().is_empty()
    }

    /// Whether the messages in the queue wait although no Turn runs.
    pub(crate) fn holds_queue(&self) -> bool {
        let queue = self.open_thread().and_then(|id| self.index.queue(id));
        queue.is_some_and(|queue| queue.held)
    }

    /// Whether a Pending message is being edited in the composer that shows.
    pub(crate) fn is_editing_pending(&self) -> bool {
        self.pending.edit.is_some() && self.subagent.is_none()
    }

    /// The Pending message that has the focus.
    pub(crate) fn selected_pending(&self) -> Option<&ItemId> {
        let selected = self.pending.selected.as_ref();
        let selected = selected.filter(|_| self.focus == Focus::Pending);
        selected.map(|selected| &selected.id)
    }

    /// The open Thread's queue with the changes that Steady hasn't answered yet.
    fn queue(&self) -> Vec<QueuedMessage> {
        let Some(thread) = self.open_thread() else {
            return Vec::new();
        };
        let Some(mut queue) = self.index.queue(thread).cloned() else {
            return Vec::new();
        };
        for body in self.unanswered.values() {
            change_queue(&mut queue, thread, body);
        }
        queue.messages
    }

    /// The Pending messages in the order that the agent gets them. A Subagent's View has none.
    pub(crate) fn pending_messages(&self) -> Vec<PendingMessage> {
        if self.open_thread().is_none() || self.subagent.is_some() {
            return Vec::new();
        }
        let items = self.items.as_slice();
        let sent = unread_messages(items).into_iter().filter_map(|at| {
            let ItemKind::UserMessage {
                text, attachments, ..
            } = &items[at].kind
            else {
                return None;
            };
            let stored = attachments.iter().filter_map(Attachment::stored);
            Some(PendingMessage {
                id: items[at].id.clone(),
                text: text.clone(),
                attachments: stored.cloned().collect(),
                state: PendingState::Sent,
            })
        });
        // The log may have one already that the record still has.
        let queue = self.queue().into_iter();
        let queue = queue.filter(|message| self.items.get(&message.id).is_none());
        let queued = queue.map(|message| PendingMessage {
            id: message.id,
            text: message.text,
            attachments: message.attachments,
            state: PendingState::Queued,
        });
        let mut messages: Vec<_> = sent.chain(queued).collect();
        if let Some(edit) = &self.pending.edit {
            match messages.iter_mut().find(|message| message.id == edit.id) {
                Some(message) => message.state = PendingState::Editing,
                // It was taken back, or is on its way from the queue into the log.
                None => messages.insert(
                    edit.at.min(messages.len()),
                    PendingMessage {
                        id: edit.id.clone(),
                        text: edit.original.text.clone(),
                        attachments: edit.original.attachments.clone(),
                        state: PendingState::Editing,
                    },
                ),
            }
        }
        messages
    }

    /// The same, after the one that couldn't be taken back in time, if there is one.
    pub(crate) fn pending_rows(&self) -> Vec<PendingMessage> {
        let mut messages = self.pending_messages();
        let too_late = self.pending.too_late.as_ref();
        if let Some(TooLate { message, .. }) = too_late.filter(|_| self.subagent.is_none()) {
            // The log says a little later that it was read.
            messages.retain(|it| it.id != message.id);
            messages.insert(0, message.clone());
        }
        messages
    }

    /// Whether the agent waits for the answer to a question.
    fn is_question_open(&self) -> bool {
        let mut items = self.items.as_slice().iter();
        let in_log = items.any(|item| {
            matches!(item.kind, ItemKind::Question { blocking: true, .. })
                && item.resolution.is_none()
                && item.rewound_by.is_none()
                && item.origin == Origin::Live
        });
        // One from long ago may not be loaded.
        let needs_you = self.index.needs_you();
        let mut questions = needs_you.iter().filter(|(_, it)| it.kind == "question");
        let is_here = |it: &Option<ThreadId>| it.is_some() && it.as_ref() == self.open_thread();
        in_log || questions.any(|(_, it)| is_here(&it.thread_id))
    }
}

/// Makes the change to the queue of `thread` that `body` asks for, if it asks for one. Making it
/// again changes nothing.
fn change_queue(queue: &mut ThreadQueue, thread: &ThreadId, body: &RequestBody) {
    let messages = &mut queue.messages;
    let find =
        |messages: &[QueuedMessage], id: &ItemId| messages.iter().position(|it| it.id == *id);
    match body {
        RequestBody::ThreadQueueEdit {
            thread_id,
            item_id,
            text,
            attachments,
        } if thread_id == thread => {
            if let Some(at) = find(messages, item_id) {
                messages[at].text.clone_from(text);
                if let Some(kept) = attachments {
                    let files = &mut messages[at].attachments;
                    files.retain(|file| kept.contains(&file.content_ref));
                }
            }
        }
        RequestBody::ThreadQueueCancel { thread_id, item_id } if thread_id == thread => {
            messages.retain(|message| message.id != *item_id);
        }
        RequestBody::ThreadQueueMove {
            thread_id,
            item_id,
            before,
        } if thread_id == thread && before.as_ref() != Some(item_id) => {
            if let Some(from) = find(messages, item_id) {
                let message = messages.remove(from);
                let to = before.as_ref().and_then(|before| find(messages, before));
                let end = messages.len();
                let to = to.unwrap_or(if before.is_none() { end } else { from });
                messages.insert(to, message);
            }
        }
        _ => {}
    }
}

/// Whether this is a request about a Pending message, whose answer goes to
/// [`App::pending_answered`].
pub(super) fn is_request(body: &RequestBody) -> bool {
    matches!(
        body,
        RequestBody::ThreadMessageWithdraw { .. }
            | RequestBody::ThreadQueueEdit { .. }
            | RequestBody::ThreadQueueCancel { .. }
            | RequestBody::ThreadQueueMove { .. }
            | RequestBody::ThreadQueueSendNow { .. }
    )
}

impl PendingMessages {
    /// The composer of the message that is being edited.
    pub(super) fn composer(&self) -> Option<&Composer> {
        self.edit.as_ref().map(|edit| &edit.composer)
    }

    pub(super) fn composer_mut(&mut self) -> Option<&mut Composer> {
        self.edit.as_mut().map(|edit| &mut edit.composer)
    }

    /// Lets time pass. Returns whether a row is gone since.
    pub(super) fn tick(&mut self, passed: Duration) -> bool {
        let Some(too_late) = &mut self.too_late else {
            return false;
        };
        too_late.time_left = too_late.time_left.saturating_sub(passed);
        let is_over = too_late.time_left.is_zero();
        if is_over {
            self.too_late = None;
        }
        is_over
    }

    /// How many messages to this Thread wait for Steady's settings.
    pub(super) fn undecided(&self, thread: &ThreadId) -> usize {
        let undecided = self.undecided.iter();
        undecided.filter(|(id, _)| id == thread).count()
    }
}

impl App {
    fn pending_now(&self) -> Vec<PendingMessage> {
        self.view().pending_messages()
    }

    /// The same as the [view](ViewState::is_editing_pending) has, which is made with it.
    pub(super) fn is_editing_pending(&self) -> bool {
        self.pending_messages.edit.is_some() && self.subagent_views() == 0
    }

    /// Whether the user can change this message still.
    fn can_change(&self, message: &PendingMessage) -> bool {
        match message.state {
            PendingState::Queued => true,
            PendingState::Sent => self.view().can_take_back(),
            PendingState::Editing | PendingState::AlreadyRead => false,
        }
    }

    fn cannot_take_back(&mut self) {
        let key = self
            .loaded
            .keymap
            .key_for(Context::Pending, Action::SendMessageNow);
        let instead = key.map(|key| format!("; {key} interrupts and sends it"));
        self.inform(format!(
            "This Harness can't take back a sent message{}",
            instead.unwrap_or_default()
        ));
    }

    fn say_nothing_is_pending(&mut self) {
        let text = if self.subagent_views() > 0 {
            "Pending messages are in the Thread's own View"
        } else {
            "Nothing is pending"
        };
        self.inform(text.to_owned());
    }

    /// Edits the newest Pending message, or the one before the one that is being edited.
    pub(super) fn edit_older_pending(&mut self) -> Vec<Effect> {
        let messages = self.pending_now();
        let editing = |it: &PendingMessage| it.state == PendingState::Editing;
        let from = messages.iter().position(editing);
        let older = &messages[..from.unwrap_or(messages.len())];
        if let Some(at) = older.iter().rposition(|it| self.can_change(it)) {
            return self.edit_pending(messages[at].clone(), at);
        }
        if messages.is_empty() {
            self.say_nothing_is_pending();
        } else if from.is_some() {
            self.inform("That is the oldest pending message that you can edit".to_owned());
        } else {
            // What can be done instead is a key there.
            self.select_newest_pending();
            self.cannot_take_back();
        }
        Vec::new()
    }

    /// Edits the Pending message after the one that is being edited, or goes back to the Draft.
    pub(super) fn edit_newer_pending(&mut self) -> Vec<Effect> {
        let messages = self.pending_now();
        let editing = |it: &PendingMessage| it.state == PendingState::Editing;
        let Some(from) = messages.iter().position(editing) else {
            return Vec::new();
        };
        let newer = messages.iter().enumerate().skip(from + 1);
        match newer.clone().find(|(_, it)| self.can_change(it)) {
            Some((at, message)) => self.edit_pending(message.clone(), at),
            None => {
                let effects = self.leave_edit();
                self.set_focus(Focus::Composer);
                effects
            }
        }
    }

    /// Opens a Pending message in a composer of its own, after what was done to another is saved.
    fn edit_pending(&mut self, message: PendingMessage, at: usize) -> Vec<Effect> {
        let mut effects = self.leave_edit();
        let Some(thread_id) = self.thread.as_ref().map(|thread| thread.id.clone()) else {
            return effects;
        };
        let original = Written {
            text: message.text,
            attachments: message.attachments,
        };
        let held = match message.state {
            PendingState::Queued => Held::Queue,
            _ => {
                effects.extend(self.take_back(&message.id, &original, Then::Edit));
                Held::Asked
            }
        };
        let mut composer = Composer::with_text(self.loaded.keymap.preset(), &original.text);
        let known = self.compute_known_chips_for(&thread_id, false);
        composer.recognize_chips(&known, false);
        composer.set_attachments(original.attachments.clone());
        self.pending_messages.edit = Some(Editing {
            id: message.id,
            at,
            original,
            held,
            began_with: composer.text().to_owned(),
            composer,
        });
        self.popover.clear_open();
        self.set_focus(Focus::Composer);
        effects
    }

    /// Asks Steady to take back a message of the open Thread's that was sent. It is asked only once,
    /// though what is to become of the message may change meanwhile.
    fn take_back(&mut self, id: &ItemId, original: &Written, then: Then) -> Option<Effect> {
        let thread_id = self.thread.as_ref()?.id.clone();
        self.take_back_from(thread_id, id, original, then)
    }

    fn take_back_from(
        &mut self,
        thread_id: ThreadId,
        id: &ItemId,
        original: &Written,
        then: Then,
    ) -> Option<Effect> {
        let mut asked = self.pending_messages.withdrawals.iter_mut();
        if let Some(asked) = asked.find(|it| it.thread_id == thread_id && it.id == *id) {
            asked.then = then;
            return None;
        }
        self.pending_messages.withdrawals.push(Withdrawal {
            thread_id: thread_id.clone(),
            id: id.clone(),
            original: original.clone(),
            then,
        });
        Some(Effect::Request(RequestBody::ThreadMessageWithdraw {
            thread_id,
            item_id: id.clone(),
        }))
    }

    /// Saves the edit, or cancels its message if nothing is left of the text.
    pub(super) fn save_edit(&mut self) -> Vec<Effect> {
        let Some(edit) = self.pending_messages.edit.take() else {
            return Vec::new();
        };
        self.start_composer();
        self.popover.clear_open();
        if edit.composer.text().trim().is_empty() {
            self.cancel_edited(edit).into_iter().collect()
        } else {
            self.commit_edit(edit).into_iter().collect()
        }
    }

    /// Goes on to something else than the edit, whose changes are saved. That doesn't cancel a
    /// message without any text left.
    fn leave_edit(&mut self) -> Vec<Effect> {
        let Some(mut edit) = self.pending_messages.edit.take() else {
            return Vec::new();
        };
        self.start_composer();
        self.popover.clear_open();
        edit.restore_if_blank();
        self.commit_edit(edit).into_iter().collect()
    }

    fn commit_edit(&mut self, mut edit: Editing) -> Option<Effect> {
        let is_changed = edit.is_changed();
        let written = if is_changed {
            Written {
                text: self.rewrite_skills(edit.composer.text()),
                attachments: edit.composer.take_attachments(),
            }
        } else {
            edit.original.clone()
        };
        match edit.held {
            Held::Queue if !is_changed => None,
            Held::Queue => {
                let thread = self.thread.as_mut()?;
                thread.forget_sent(&edit.original.text);
                thread.note_sent(&written.text);
                let files = refs(&written.attachments);
                let body = RequestBody::ThreadQueueEdit {
                    thread_id: thread.id.clone(),
                    item_id: edit.id,
                    text: written.text.clone(),
                    attachments: (files != refs(&edit.original.attachments)).then_some(files),
                };
                let saving = &mut self.pending_messages.saving;
                saving.push((body.clone(), written));
                Some(Effect::Request(body))
            }
            Held::Asked => self.take_back(&edit.id, &edit.original, Then::Send(written)),
            Held::Here => {
                let thread_id = self.thread.as_ref()?.id.clone();
                Some(self.send_again(thread_id, written))
            }
        }
    }

    /// Sends a message that was taken back.
    fn send_again(&mut self, thread_id: ThreadId, written: Written) -> Effect {
        // A steer is refused while the agent waits for an answer.
        let is_open = self.view().open_thread() == Some(&thread_id);
        let follow_up = if is_open && self.view().is_question_open() {
            FollowUp::Queue
        } else {
            FollowUp::Steer
        };
        self.send_written(thread_id, written, follow_up)
    }

    fn send_written(
        &mut self,
        thread_id: ThreadId,
        written: Written,
        follow_up: FollowUp,
    ) -> Effect {
        if let Some(thread) = self.thread.as_mut().filter(|it| it.id == thread_id) {
            thread.forget_sent(&written.text);
            thread.note_sent(&written.text);
        }
        let body = RequestBody::ThreadSend {
            thread_id,
            attachments: refs(&written.attachments),
            text: written.text,
            follow_up: Some(follow_up),
        };
        self.lifecycle.sending(&body, written.attachments);
        Effect::Request(body)
    }

    fn cancel_edited(&mut self, edit: Editing) -> Option<Effect> {
        self.forget_sent_message(&edit.original.text);
        match edit.held {
            Held::Queue => {
                let thread_id = self.thread.as_ref()?.id.clone();
                Some(Effect::Request(RequestBody::ThreadQueueCancel {
                    thread_id,
                    item_id: edit.id,
                }))
            }
            Held::Asked => self.take_back(&edit.id, &edit.original, Then::Cancel),
            Held::Here => {
                self.inform("Cancelled the message".to_owned());
                None
            }
        }
    }

    /// Has a message that was cancelled not be recalled any more.
    fn forget_sent_message(&mut self, text: &str) {
        if let Some(thread) = &mut self.thread {
            thread.forget_sent(text);
        }
    }

    /// Puts what is being written in place of a message in front of the Draft, where it can be
    /// written on.
    fn keep_edit_as_draft(&mut self) {
        let Some(edit) = self.pending_messages.edit.take() else {
            return;
        };
        let mut composer = edit.composer;
        if composer.text().trim().is_empty() {
            return;
        }
        let mut draft = std::mem::take(&mut self.composer);
        composer.append(draft.draft());
        composer.attach(draft.take_attachments());
        self.composer = composer;
        self.since_typed = Duration::ZERO;
    }

    /// Ends the edit, as the Thread is left or `stead` quits. What would be lost with it goes into
    /// the Draft: changes that weren't saved, and a message that was taken back.
    pub(super) fn put_edit_aside(&mut self) {
        let Some(edit) = &mut self.pending_messages.edit else {
            return;
        };
        edit.restore_if_blank();
        if edit.held == Held::Queue && !edit.is_changed() {
            self.pending_messages.edit = None;
            return;
        }
        if edit.held == Held::Asked {
            let (id, original) = (edit.id.clone(), edit.original.clone());
            // It was asked already.
            let _ = self.take_back(&id, &original, Then::Nothing);
        }
        self.keep_edit_as_draft();
    }

    /// Closes the open Thread's part of this, before it is left.
    pub(super) fn leave_pending(&mut self) {
        self.put_edit_aside();
        self.pending_messages.selected = None;
        self.pending_messages.too_late = None;
    }

    /// Puts the messages back that wait for Steady's settings, before `stead` quits.
    pub(super) fn keep_undecided(&mut self) {
        for (thread_id, written) in std::mem::take(&mut self.pending_messages.undecided) {
            self.put_in_draft(thread_id, written);
        }
    }

    fn put_in_draft(&mut self, thread_id: ThreadId, written: Written) {
        self.restore_in(thread_id.clone(), &written.text);
        self.composer_of(thread_id).attach(written.attachments);
    }

    /// Gives the newest Pending message the focus.
    pub(super) fn select_newest_pending(&mut self) {
        let messages = self.pending_now();
        match messages.last() {
            Some(message) => self.select_pending(message, messages.len() - 1),
            None => self.say_nothing_is_pending(),
        }
    }

    /// Gives this Pending message the focus, if it is one still.
    pub(super) fn select_pending_id(&mut self, id: &ItemId) {
        let messages = self.pending_now();
        if let Some(at) = messages.iter().position(|it| it.id == *id) {
            self.select_pending(&messages[at], at);
        }
    }

    fn select_pending(&mut self, message: &PendingMessage, at: usize) {
        self.set_focus(Focus::Pending);
        self.pending_messages.selected = Some(Selected {
            id: message.id.clone(),
            text: message.text.clone(),
            at,
        });
    }

    /// Moves the focus through the Pending messages. After the last one comes the composer.
    pub(super) fn step_pending(&mut self, action: Action) {
        let messages = self.pending_now();
        let Some(at) = self.selected_at(&messages) else {
            return;
        };
        let to = match action {
            Action::SelectNext => at + 1,
            Action::SelectPrevious => at.saturating_sub(1),
            Action::SelectFirst => 0,
            _ => messages.len() - 1,
        };
        match messages.get(to) {
            Some(message) => self.select_pending(message, to),
            None => self.set_focus(Focus::Composer),
        }
    }

    /// Where the selected message is among these, whose id may be a new one. Once it is gone, that is
    /// where it was.
    fn selected_at(&self, messages: &[PendingMessage]) -> Option<usize> {
        let selected = self.pending_messages.selected.as_ref()?;
        let last = messages.len().checked_sub(1)?;
        let same_id = messages.iter().position(|it| it.id == selected.id);
        let same_text = || messages.iter().position(|it| it.text == selected.text);
        Some(same_id.or_else(same_text).unwrap_or(selected.at.min(last)))
    }

    fn selected_pending(&self) -> Option<(usize, Vec<PendingMessage>)> {
        if self.focus != Focus::Pending {
            return None;
        }
        let messages = self.pending_now();
        Some((self.selected_at(&messages)?, messages))
    }

    /// What a key does with the selected Pending message.
    pub(super) fn act_on_pending(&mut self, action: Action) -> Vec<Effect> {
        let Some((at, messages)) = self.selected_pending() else {
            return Vec::new();
        };
        let message = messages[at].clone();
        match action {
            Action::EditMessage if message.state == PendingState::Editing => {
                self.set_focus(Focus::Composer);
                Vec::new()
            }
            Action::EditMessage if self.can_change(&message) => self.edit_pending(message, at),
            Action::EditMessage => {
                self.cannot_take_back();
                Vec::new()
            }
            Action::CancelMessage => self.cancel_pending(message).into_iter().collect(),
            Action::MoveMessageDown | Action::MoveMessageUp => {
                let down = action == Action::MoveMessageDown;
                self.move_pending(&message, down).into_iter().collect()
            }
            _ => self.send_pending_now(message).into_iter().collect(),
        }
    }

    fn cancel_pending(&mut self, message: PendingMessage) -> Option<Effect> {
        match message.state {
            PendingState::Editing => {
                let edit = self.pending_messages.edit.take()?;
                return self.cancel_edited(edit);
            }
            _ if !self.can_change(&message) => {
                self.cannot_take_back();
                return None;
            }
            PendingState::Queued => {}
            _ => {
                let original = Written {
                    text: message.text,
                    attachments: message.attachments,
                };
                return self.take_back(&message.id, &original, Then::Cancel);
            }
        }
        self.forget_sent_message(&message.text);
        Some(Effect::Request(RequestBody::ThreadQueueCancel {
            thread_id: self.thread.as_ref()?.id.clone(),
            item_id: message.id,
        }))
    }

    fn move_pending(&mut self, message: &PendingMessage, down: bool) -> Option<Effect> {
        let queue = self.view().queue();
        let Some(at) = queue.iter().position(|it| it.id == message.id) else {
            self.inform("Only queued messages can be reordered".to_owned());
            return None;
        };
        let before = if down {
            // It is the last one already.
            queue.get(at + 1)?;
            queue.get(at + 2)
        } else {
            Some(&queue[at.checked_sub(1)?])
        };
        Some(Effect::Request(RequestBody::ThreadQueueMove {
            thread_id: self.thread.as_ref()?.id.clone(),
            item_id: message.id.clone(),
            before: before.map(|message| message.id.clone()),
        }))
    }

    /// Has the agent get a message without waiting for what goes on.
    fn send_pending_now(&mut self, message: PendingMessage) -> Option<Effect> {
        let thread_id = self.thread.as_ref()?.id.clone();
        let body = match message.state {
            PendingState::Editing => {
                self.inform("Save the edit first".to_owned());
                return None;
            }
            PendingState::Queued => RequestBody::ThreadQueueSendNow {
                thread_id,
                item_id: message.id,
            },
            // Steady sends it again by itself once the Turn is interrupted.
            _ if self.view().can_take_back() => {
                self.inform("Interrupting the Turn for the message".to_owned());
                RequestBody::ThreadInterrupt { thread_id }
            }
            // The Harness may leave it unanswered then, so it goes out again.
            _ => {
                self.inform("Interrupting the Turn for the message".to_owned());
                let body = RequestBody::ThreadInterruptAndSend {
                    thread_id,
                    text: message.text,
                    attachments: refs(&message.attachments),
                };
                self.lifecycle.sending(&body, message.attachments);
                body
            }
        };
        self.set_focus(Focus::Composer);
        Some(Effect::Request(body))
    }

    /// Sends the oldest queued message now.
    pub(super) fn send_oldest_queued(&mut self) -> Vec<Effect> {
        let mut messages = self.pending_now().into_iter();
        match messages.find(|it| it.state == PendingState::Queued) {
            Some(message) => self.send_pending_now(message).into_iter().collect(),
            None => {
                self.inform("Nothing is queued".to_owned());
                Vec::new()
            }
        }
    }

    /// Which way the other way is for a message that is sent now.
    pub(super) fn other_way(&self) -> OtherWay {
        let view = self.view();
        if view.is_question_open() {
            OtherWay::Queue
        } else if !matches!(
            view.status,
            ThreadStatus::Working | ThreadStatus::Interrupting
        ) {
            OtherWay::Same
        } else if view.can(STEER) || view.capabilities().is_empty() {
            OtherWay::Opposite
        } else {
            OtherWay::Interrupt
        }
    }

    /// Keeps a message until Steady has said which way its settings have one go.
    pub(super) fn send_opposite(
        &mut self,
        text: String,
        attachments: Vec<StoredAttachment>,
    ) -> Option<Effect> {
        let thread_id = self.thread.as_ref()?.id.clone();
        let written = Written { text, attachments };
        self.pending_messages.undecided.push((thread_id, written));
        Some(Effect::Request(RequestBody::SettingsText))
    }

    /// Sends the messages that waited for Steady's settings, now that it has answered.
    pub(super) fn send_undecided(&mut self) -> Vec<Effect> {
        let undecided = std::mem::take(&mut self.pending_messages.undecided);
        if undecided.is_empty() {
            return Vec::new();
        }
        self.changed = true;
        let follow_up = if self.settings.queues_follow_ups() {
            FollowUp::Steer
        } else {
            FollowUp::Queue
        };
        let sent = undecided.into_iter();
        sent.map(|(thread_id, written)| self.send_written(thread_id, written, follow_up))
            .collect()
    }

    /// Takes Steady's answer to a request that [is about a Pending message](is_request).
    pub(super) fn pending_answered(&mut self, body: RequestBody, outcome: Outcome) -> Vec<Effect> {
        let saved = self.pending_messages.saving.iter();
        let saved = saved.map(|(asked, _)| asked).position(|it| *it == body);
        let saved = saved.map(|at| self.pending_messages.saving.remove(at).1);
        let is_gone = matches!(
            &outcome,
            Outcome::Error(error) if error.code == ErrorCode::UnknownQueuedMessage
        );
        match (body, outcome) {
            (RequestBody::ThreadMessageWithdraw { thread_id, item_id }, outcome) => {
                return self
                    .withdrawal_answered(&thread_id, &item_id, outcome)
                    .into_iter()
                    .collect();
            }
            // It has gone out meanwhile. Whether the agent has read it only Steady can say.
            (
                RequestBody::ThreadQueueEdit {
                    thread_id, item_id, ..
                },
                _,
            ) if is_gone => {
                let written = saved.unwrap_or_default();
                let then = Then::Send(written.clone());
                let effect = self.take_back_from(thread_id, &item_id, &written, then);
                return effect.into_iter().collect();
            }
            (RequestBody::ThreadQueueCancel { thread_id, item_id }, _) if is_gone => {
                let original = Written::default();
                let effect = self.take_back_from(thread_id, &item_id, &original, Then::Cancel);
                return effect.into_iter().collect();
            }
            (RequestBody::ThreadQueueSendNow { .. }, _) if is_gone => {
                self.inform("It has been sent already".to_owned());
            }
            (RequestBody::ThreadQueueEdit { thread_id, .. }, Outcome::Error(error)) => {
                let written = saved.unwrap_or_default();
                if let Some(thread) = self.thread.as_mut().filter(|it| it.id == thread_id) {
                    thread.forget_sent(&written.text);
                }
                self.put_in_draft(thread_id, written);
                self.fail(error.message);
            }
            (_, Outcome::Error(error)) => self.fail(error.message),
            (RequestBody::ThreadQueueSendNow { thread_id, .. }, Outcome::Result(_)) => {
                self.index.sent(&thread_id);
                self.inform("The queued message goes out now".to_owned());
            }
            (body, Outcome::Result(_)) => {
                // Until the record comes, which says the same.
                let (RequestBody::ThreadQueueEdit { thread_id, .. }
                | RequestBody::ThreadQueueCancel { thread_id, .. }
                | RequestBody::ThreadQueueMove { thread_id, .. }) = &body
                else {
                    return Vec::new();
                };
                self.in_place(|app| {
                    if let Some(queue) = app.index.queue_mut(thread_id) {
                        change_queue(queue, thread_id, &body);
                    }
                });
                if matches!(body, RequestBody::ThreadQueueCancel { .. }) {
                    self.inform("Cancelled the message".to_owned());
                }
            }
        }
        Vec::new()
    }

    /// Takes Steady's answer to whether a message was taken back in time.
    fn withdrawal_answered(
        &mut self,
        thread_id: &ThreadId,
        id: &ItemId,
        outcome: Outcome,
    ) -> Option<Effect> {
        let mut asked = self.pending_messages.withdrawals.iter();
        let at = asked.position(|it| it.thread_id == *thread_id && it.id == *id)?;
        let Withdrawal { original, then, .. } = self.pending_messages.withdrawals.remove(at);
        let is_open = self.view().open_thread() == Some(thread_id);
        let refusal = match outcome {
            Outcome::Result(ResponseBody::ThreadMessageWithdrawn {
                outcome: WithdrawalOutcome::Withdrawn,
            }) => {
                if is_open {
                    self.forget_sent_message(&original.text);
                }
                match then {
                    Then::Edit => {
                        if let Some(edit) = &mut self.pending_messages.edit {
                            edit.held = Held::Here;
                        }
                    }
                    Then::Send(written) => {
                        return Some(self.send_again(thread_id.clone(), written));
                    }
                    Then::Cancel => self.inform("Cancelled the message".to_owned()),
                    Then::Nothing => {}
                }
                return None;
            }
            Outcome::Result(_) => None,
            Outcome::Error(error) => Some(error.message),
        };
        // It stays as it is, and what was written in its place is kept.
        let is_kept = match then {
            Then::Edit => {
                let edit = self.pending_messages.edit.as_ref();
                // While a message can't be taken back, there is no use for its own text.
                let is_worth_it = refusal.is_none() || edit.is_some_and(Editing::is_changed);
                if is_worth_it {
                    self.keep_edit_as_draft();
                } else {
                    self.pending_messages.edit = None;
                    self.start_composer();
                }
                is_worth_it
            }
            Then::Send(written) => {
                self.put_in_draft(thread_id.clone(), written);
                true
            }
            Then::Cancel | Then::Nothing => false,
        };
        let kept = if is_kept {
            "; your edit is in the Draft"
        } else {
            ""
        };
        match refusal {
            Some(refusal) => self.fail(format!("{refusal}{kept}")),
            None => {
                if is_open {
                    self.say_too_late(id, original);
                }
                self.inform(format!("The agent had read the message already{kept}"));
            }
        }
        None
    }

    /// Has a row say for a while that the agent had read this message already.
    fn say_too_late(&mut self, id: &ItemId, original: Written) {
        // The log has it as it was read.
        let item = self.thread.as_ref().and_then(|thread| thread.items.get(id));
        let text = match item.map(|item| &item.kind) {
            Some(ItemKind::UserMessage { text, .. }) => text.clone(),
            _ => original.text,
        };
        self.pending_messages.too_late = Some(TooLate {
            message: PendingMessage {
                id: id.clone(),
                text,
                attachments: original.attachments,
                state: PendingState::AlreadyRead,
            },
            time_left: TOO_LATE_TIME,
        });
    }

    /// Follows what has become of the message that is edited and of the selected one. It is called
    /// after every input.
    pub(super) fn sync_pending(&mut self) -> Vec<Effect> {
        let effect = self.follow_edited();
        self.follow_selected();
        effect.into_iter().collect()
    }

    /// Takes back the message that is edited once it has left the queue, or keeps the edit as the
    /// Draft if it is too late for that.
    fn follow_edited(&mut self) -> Option<Effect> {
        self.pending_messages.edit.as_ref()?;
        let editing = |it: &PendingMessage| it.state == PendingState::Editing;
        let place = self.pending_now().iter().position(editing);
        let edit = self.pending_messages.edit.as_mut()?;
        edit.at = place.unwrap_or(edit.at);
        let item = self.thread.as_ref()?.items.get(&edit.id)?;
        if edit.held != Held::Queue {
            return None;
        }
        let (id, original) = (edit.id.clone(), edit.original.clone());
        if item.turn_id.is_some() {
            self.keep_edit_as_draft();
            self.say_too_late(&id, original);
            self.inform("The agent has read the message; your edit is in the Draft".to_owned());
            return None;
        }
        edit.held = Held::Asked;
        self.take_back(&id, &original, Then::Edit)
    }

    /// Keeps the focus on the selected message under its new id, or on the one in its place. Without
    /// any left, the composer gets it.
    fn follow_selected(&mut self) {
        if self.focus != Focus::Pending {
            self.pending_messages.selected = None;
            return;
        }
        let messages = self.pending_now();
        match self.selected_at(&messages) {
            Some(at) => {
                let message = &messages[at];
                self.pending_messages.selected = Some(Selected {
                    id: message.id.clone(),
                    text: message.text.clone(),
                    at,
                });
            }
            None => self.set_focus(Focus::Composer),
        }
    }
}

/// What names these files in a request.
fn refs(files: &[StoredAttachment]) -> Vec<ContentRef> {
    files.iter().map(|file| file.content_ref.clone()).collect()
}

/// Where the user's messages are that were sent and that the agent hasn't read. One that was sent
/// while nothing went on isn't among them: it starts a Turn, so it is a part of the conversation at
/// once.
pub(crate) fn unread_messages(items: &[Item]) -> Vec<usize> {
    let mut unread = Vec::new();
    let mut is_running = false;
    let mut waits = false;
    let mut started: HashSet<&TurnId> = HashSet::new();
    // The Turn of an earlier message that hadn't started yet when that was sent.
    let mut due: Option<&TurnId> = None;
    for (at, item) in items.iter().enumerate() {
        if item.scope.is_some() || item.origin != Origin::Live {
            continue;
        }
        match &item.kind {
            ItemKind::TurnStarted { .. } => {
                is_running = true;
                due = due.filter(|due| Some(*due) != item.turn_id.as_ref());
                started.extend(&item.turn_id);
            }
            ItemKind::TurnFinished { .. } => is_running = false,
            ItemKind::UserMessage {
                withdrawn: false,
                sender,
                ..
            } if item.rewound_by.is_none() => match &item.turn_id {
                Some(turn) => {
                    if !is_running && !started.contains(turn) {
                        due = Some(turn);
                    }
                }
                None => {
                    if sender.is_none() && (is_running || waits || due.is_some()) {
                        unread.push(at);
                    }
                    waits = true;
                }
            },
            ItemKind::UserMessage { .. } => {}
            // The start of the Turn that runs may not be loaded.
            _ if started.is_empty() => is_running |= item.turn_id.is_some(),
            _ => {}
        }
    }
    unread
}
