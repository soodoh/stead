//! The open Thread's Pending messages: the ones that its agent hasn't read yet, and what the user
//! can still do with them.
//!
//! One is either in the Thread's queue at Steady, whose record says so, or it was sent and is in
//! the Thread log without a Turn. A message keeps its id when it goes from the one to the other.
//!
//! A queued message is changed in the queue. A sent one is taken back once its edit changes it, where
//! the Harness can do that, and sent again. Whether it was in time only Steady can say, so what is to become of the
//! message then [waits for the answer](Withdrawal). An edit has a composer of its own, so that the
//! Draft stays as it is.

use std::collections::HashSet;
use std::time::Duration;

use stead_protocol::request::{
    ErrorCode, FollowUp, Outcome, RequestBody, ResponseBody, WithdrawalOutcome,
};
use stead_protocol::thread::{QueuedMessage, ThreadQueue};
use stead_protocol::thread_log::{
    Attachment, ItemId, ItemKind, Origin, StoredAttachment, ThreadId,
};

use super::drafts::refs;
use super::{App, Effect, Focus, ThreadStatus, ViewState};
use crate::composer::Composer;
use crate::keymap::{Action, Context};
use crate::render::folding::unread_messages;

/// What the Harness's live capabilities say of messages to a running Turn, by their names in
/// `stead-harness`.
const STEER: &str = "steer";
const TAKES_BACK: &str = "withdraw_steer";
const REPORTS_READ: &str = "reports_steer_read";

/// How long a row says that the agent had read its message before it could be taken back.
const TOO_LATE_TIME: Duration = Duration::from_secs(5);

/// A row above the composer: a message that the agent hasn't read, or one that it read before it
/// could be taken back.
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
    /// The edits of queued messages that Steady hasn't answered, without those that something newer
    /// was decided after.
    saving: Vec<(RequestBody, Written)>,
    /// The messages that go the other way than Steady's settings say, which it was asked for.
    undecided: Vec<(ThreadId, Written)>,
    /// The messages that were queued from here.
    queued_here: HashSet<ItemId>,
}

#[derive(Clone, Debug)]
struct Selected {
    id: ItemId,
    /// What it says, by which it is found again under a new id: a Stop puts a sent message back in
    /// the queue under one.
    text: String,
    /// Its place among the others.
    at: usize,
    /// Whether the user cancelled it, so that another one is selected once it is gone.
    is_cancelled: bool,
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
    /// Whether that is from an earlier edit, which only this one has now.
    is_unsaved: bool,
    /// What the queue had as the edit began. A message that a Stop puts back there is a new one.
    queued: Vec<ItemId>,
}

/// Where the message is that is being edited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Held {
    /// In the queue.
    Queue,
    /// The Harness has it, and Steady wasn't asked for it, since nothing is changed yet.
    Sent,
    /// Steady was asked to take it back.
    Asked,
    /// It was taken back, so only the edit has it.
    Here,
}

impl Editing {
    /// Goes on with the message under the id that it has in the queue now, where it says what it said
    /// at first.
    fn follow_into_queue(&mut self, id: ItemId, original: Written) {
        self.id = id;
        self.held = Held::Queue;
        self.is_unsaved = false;
        self.began_with.clone_from(&original.text);
        self.original = original;
    }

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
        self.is_unsaved
            || self.composer.text() != self.began_with
            || refs(&self.composer.attachments()) != refs(&self.original.attachments)
    }
}

/// A text with its files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Written {
    text: String,
    attachments: Vec<StoredAttachment>,
}

impl From<PendingMessage> for Written {
    fn from(message: PendingMessage) -> Self {
        Self {
            text: message.text,
            attachments: message.attachments,
        }
    }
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
    /// What the queue had when it was asked for, or as its edit began.
    queued: Vec<ItemId>,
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

/// Which way a message goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Way {
    /// As Steady's settings have it, which with nothing running is the only way.
    Usual,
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

    /// Whether a sent message may be taken back. Without a Harness session that says what it
    /// can do, no Harness has the message yet, and Steady can give it back itself.
    pub(crate) fn can_take_back(&self) -> bool {
        self.can(TAKES_BACK) || self.capabilities().is_empty()
    }

    /// Whether the user can change this message still.
    pub(crate) fn can_change(&self, message: &PendingMessage) -> bool {
        match message.state {
            PendingState::Queued => true,
            PendingState::Sent => self.can_take_back(),
            PendingState::Editing | PendingState::AlreadyRead => false,
        }
    }

    /// Whether the messages in the queue wait although no Turn runs.
    pub(crate) fn holds_queue(&self) -> bool {
        let queue = self.open_thread().and_then(|id| self.index.queue(id));
        queue.is_some_and(|queue| queue.held)
    }

    /// Whether a Pending message is being edited in the composer that shows.
    pub(crate) fn is_editing_pending(&self) -> bool {
        self.pending_messages.edit.is_some() && self.subagent.is_none()
    }

    /// The Pending message that has the focus.
    pub(crate) fn selected_pending(&self) -> Option<&ItemId> {
        let selected = self.pending_messages.selected.as_ref();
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
        let mut messages: Vec<_> = sent.collect();
        // Edits that go out once their messages are taken back.
        let mut replaced = Vec::new();
        for asked in &self.pending_messages.withdrawals {
            let Then::Send(written) = &asked.then else {
                continue;
            };
            let item = self.items.get(&asked.id);
            let is_read = item.is_some_and(|item| item.turn_id.is_some());
            if Some(&asked.thread_id) != self.open_thread() || is_read {
                continue;
            }
            replaced.push(&asked.id);
            let message = PendingMessage {
                id: asked.id.clone(),
                text: written.text.clone(),
                attachments: written.attachments.clone(),
                state: PendingState::Sent,
            };
            match messages.iter_mut().find(|it| it.id == asked.id) {
                Some(old) => *old = message,
                None => messages.push(message),
            }
        }
        // The log may have one already that the record still has.
        let queue = self.queue().into_iter();
        let queue =
            queue.filter(|it| self.items.get(&it.id).is_none() && !replaced.contains(&&it.id));
        messages.extend(queue.map(|message| PendingMessage {
            id: message.id,
            text: message.text,
            attachments: message.attachments,
            state: PendingState::Queued,
        }));
        if let Some(edit) = &self.pending_messages.edit {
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
        let too_late = self.pending_messages.too_late.as_ref();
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

/// Whether this asks to change the text of this queued message.
fn is_edit_of(body: &RequestBody, id: &ItemId) -> bool {
    matches!(body, RequestBody::ThreadQueueEdit { item_id, .. } if item_id == id)
}

/// Where the message is that is being edited, if one is.
fn place_of_edited(messages: &[PendingMessage]) -> Option<usize> {
    let mut messages = messages.iter();
    messages.position(|message| message.state == PendingState::Editing)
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
    /// Takes note of a message that was sent from here and queued.
    pub(super) fn queued(&mut self, id: ItemId) {
        self.queued_here.insert(id);
    }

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

    /// Has the answers to the edits of this message not matter any more that were saved so far.
    fn supersede_saves(&mut self, id: &ItemId) {
        self.saving.retain(|(body, _)| !is_edit_of(body, id));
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

    fn can_change(&self, message: &PendingMessage) -> bool {
        self.view().can_change(message)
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
        let from = place_of_edited(&messages);
        let older = &messages[..from.unwrap_or(messages.len())];
        if let Some(at) = older.iter().rposition(|it| self.can_change(it)) {
            return self.edit_pending(messages[at].clone(), at);
        }
        if messages.is_empty() {
            self.say_nothing_is_pending();
        } else if from.is_some() {
            self.inform("That is the oldest Pending message that you can edit".to_owned());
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
        let Some(from) = place_of_edited(&messages) else {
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
        let effects = self.leave_edit();
        let Some(thread_id) = self.thread.as_ref().map(|thread| thread.id.clone()) else {
            return effects;
        };
        let id = message.id.clone();
        let is_queued = message.state == PendingState::Queued;
        let original = Written::from(message);
        let mut asked = self.pending_messages.withdrawals.iter_mut();
        let held = match asked.find(|it| it.thread_id == thread_id && it.id == id) {
            // An edit that waits for the answer is gone on with.
            Some(asked) => {
                asked.then = Then::Edit;
                Held::Asked
            }
            None if is_queued => Held::Queue,
            None => Held::Sent,
        };
        let queued = self.queued_ids(&thread_id);
        let mut composer = Composer::with_text(self.loaded.keymap.preset(), &original.text);
        let known = self.compute_known_chips_for(&thread_id, false);
        composer.recognize_chips(&known, false);
        composer.set_attachments(original.attachments.clone());
        self.pending_messages.edit = Some(Editing {
            id,
            at,
            original,
            held,
            began_with: composer.text().to_owned(),
            is_unsaved: held == Held::Asked,
            composer,
            queued,
        });
        self.popover.clear_open();
        self.set_focus(Focus::Composer);
        effects
    }

    /// The ids of the messages in a Thread's queue.
    fn queued_ids(&self, thread_id: &ThreadId) -> Vec<ItemId> {
        let queue = self.index.queue(thread_id).into_iter();
        let messages = queue.flat_map(|queue| &queue.messages);
        messages.map(|message| message.id.clone()).collect()
    }

    /// The new id of a message that a Stop has put back in the queue, which didn't have it when it
    /// had these. A message that was queued from here isn't one, though it may say the same.
    fn put_back_as(&self, thread_id: &ThreadId, text: &str, queued: &[ItemId]) -> Option<ItemId> {
        let is_send = |body: &RequestBody| matches!(body, RequestBody::ThreadSend { text: sent, .. } if sent == text);
        // Which one that is isn't known until it is answered.
        if self.unanswered.values().any(is_send) {
            return None;
        }
        let messages = &self.index.queue(thread_id)?.messages;
        let queued_here = &self.pending_messages.queued_here;
        let is_it = |it: &&QueuedMessage| {
            it.text == text && !queued.contains(&it.id) && !queued_here.contains(&it.id)
        };
        messages.iter().find(is_it).map(|it| it.id.clone())
    }

    /// Asks Steady to take back a message of the open Thread's that was sent.
    fn take_back(&mut self, id: &ItemId, original: &Written, then: Then) -> Option<Effect> {
        let thread_id = self.thread.as_ref()?.id.clone();
        let queued = self.queued_ids(&thread_id);
        self.take_back_from(Withdrawal {
            thread_id,
            id: id.clone(),
            original: original.clone(),
            queued,
            then,
        })
    }

    /// Takes back the message that is edited.
    fn take_back_edited(&mut self, edit: &Editing, then: Then) -> Option<Effect> {
        self.take_back_from(Withdrawal {
            thread_id: self.thread.as_ref()?.id.clone(),
            id: edit.id.clone(),
            original: edit.original.clone(),
            queued: edit.queued.clone(),
            then,
        })
    }

    /// Asks Steady for a message. It is asked only once, though what is to become of the message may
    /// change meanwhile.
    fn take_back_from(&mut self, withdrawal: Withdrawal) -> Option<Effect> {
        let Withdrawal { thread_id, id, .. } = &withdrawal;
        self.pending_messages.supersede_saves(id);
        let mut asked = self.pending_messages.withdrawals.iter_mut();
        if let Some(asked) = asked.find(|it| it.thread_id == *thread_id && it.id == *id) {
            asked.then = withdrawal.then;
            return None;
        }
        let body = RequestBody::ThreadMessageWithdraw {
            thread_id: thread_id.clone(),
            item_id: id.clone(),
        };
        self.pending_messages.withdrawals.push(withdrawal);
        Some(Effect::Request(body))
    }

    /// Saves the edit, or cancels its message if nothing is left of the text.
    pub(super) fn save_edit(&mut self) -> Vec<Effect> {
        if self.waits_for_upload() {
            return Vec::new();
        }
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
        let edit = self.pending_messages.edit.as_ref();
        if edit.is_some_and(|edit| edit.composer.uploading().is_some()) {
            // A file on its way can't be saved with the message, and stays in the Draft.
            self.put_edit_aside();
            self.start_composer();
            return Vec::new();
        }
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
            Held::Queue | Held::Sent if !is_changed => None,
            Held::Queue => {
                let thread_id = self.thread.as_ref()?.id.clone();
                Some(self.save_in_queue(thread_id, edit.id, &edit.original, written))
            }
            Held::Sent | Held::Asked => self.take_back_edited(&edit, Then::Send(written)),
            Held::Here => {
                let thread_id = self.thread.as_ref()?.id.clone();
                Some(self.send_again(thread_id, written))
            }
        }
    }

    /// Has Steady change a message in a Thread's queue.
    fn save_in_queue(
        &mut self,
        thread_id: ThreadId,
        item_id: ItemId,
        original: &Written,
        written: Written,
    ) -> Effect {
        if let Some(thread) = self.thread.as_mut().filter(|it| it.id == thread_id) {
            thread.forget_sent(&original.text);
            thread.note_sent(&written.text);
        }
        self.pending_messages.supersede_saves(&item_id);
        let files = refs(&written.attachments);
        let body = RequestBody::ThreadQueueEdit {
            thread_id,
            item_id,
            text: written.text.clone(),
            attachments: (files != refs(&original.attachments)).then_some(files),
        };
        let saving = &mut self.pending_messages.saving;
        saving.push((body.clone(), written));
        Effect::Request(body)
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
            Held::Sent | Held::Asked => self.take_back_edited(&edit, Then::Cancel),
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

    /// Ends the edit of a message that stays as it is. What was changed is kept as the Draft. Returns
    /// whether anything was.
    fn end_edit_too_late(&mut self) -> bool {
        let edit = self.pending_messages.edit.as_ref();
        let is_kept =
            edit.is_some_and(|edit| edit.is_changed() && !edit.composer.text().trim().is_empty());
        if is_kept {
            self.keep_edit_as_draft();
        } else {
            self.pending_messages.edit = None;
            self.start_composer();
        }
        is_kept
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
        composer.append_from(std::mem::take(&mut self.composer));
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
        if matches!(edit.held, Held::Queue | Held::Sent) && !edit.is_changed() {
            self.pending_messages.edit = None;
            return;
        }
        if edit.held == Held::Asked {
            let mut asked = self.pending_messages.withdrawals.iter_mut();
            if let Some(asked) = asked.find(|it| it.id == edit.id) {
                asked.then = Then::Nothing;
            }
        }
        self.keep_edit_as_draft();
    }

    /// Closes the open Thread's part of this, before it is left.
    pub(super) fn leave_pending(&mut self) {
        self.put_edit_aside();
        self.pending_messages.selected = None;
        self.pending_messages.too_late = None;
    }

    /// Puts the messages in their Drafts that wait for an answer to go out, before `stead` quits.
    pub(super) fn keep_unsent(&mut self) {
        let mut unsent = std::mem::take(&mut self.pending_messages.undecided);
        for asked in &mut self.pending_messages.withdrawals {
            if let Then::Send(written) = std::mem::replace(&mut asked.then, Then::Nothing) {
                unsent.push((asked.thread_id.clone(), written));
            }
        }
        for (thread_id, written) in unsent {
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
            is_cancelled: false,
        });
    }

    /// Moves the focus through the Pending messages. After the last one comes the composer.
    pub(super) fn step_pending(&mut self, action: Action) {
        let messages = self.pending_now();
        let Some(selected) = self.pending_messages.selected.as_ref() else {
            return;
        };
        let place = self.selected_at(&messages);
        let at = place.unwrap_or(selected.at.min(messages.len().saturating_sub(1)));
        let to = match action {
            // It is gone, so this is the next one already.
            Action::SelectNext if place.is_none() => at,
            Action::SelectNext => at + 1,
            Action::SelectPrevious => at.saturating_sub(1),
            Action::SelectFirst => 0,
            _ => messages.len().saturating_sub(1),
        };
        match messages.get(to) {
            Some(message) => self.select_pending(message, to),
            None => self.set_focus(Focus::Composer),
        }
    }

    /// Where the selected message is among these, whose id may be a new one.
    fn selected_at(&self, messages: &[PendingMessage]) -> Option<usize> {
        let selected = self.pending_messages.selected.as_ref()?;
        let same_id = messages.iter().position(|it| it.id == selected.id);
        let same_text = || {
            let items = &self.thread.as_ref()?.items;
            let is_withdrawn = matches!(
                items.get(&selected.id)?.kind,
                ItemKind::UserMessage {
                    withdrawn: true,
                    ..
                }
            );
            let mut messages = messages.iter();
            let at = messages.position(|it| it.text == selected.text);
            at.filter(|_| is_withdrawn && !selected.is_cancelled)
        };
        same_id.or_else(same_text)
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
        if let Some(selected) = &mut self.pending_messages.selected {
            selected.is_cancelled = true;
        }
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
                let id = message.id.clone();
                return self.take_back(&id, &Written::from(message), Then::Cancel);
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
    pub(super) fn other_way(&self) -> Way {
        let view = self.view();
        if view.is_question_open() {
            Way::Queue
        } else if !matches!(
            view.status,
            ThreadStatus::Working | ThreadStatus::Interrupting
        ) {
            Way::Usual
        } else if view.can(STEER) || view.capabilities().is_empty() {
            Way::Opposite
        } else {
            Way::Interrupt
        }
    }

    /// Keeps a message until Steady has said which way its settings have one go.
    pub(super) fn send_opposite(
        &mut self,
        text: String,
        attachments: Vec<StoredAttachment>,
    ) -> Option<Effect> {
        let thread = self.thread.as_mut()?;
        thread.main.scroll = 0;
        let thread_id = thread.id.clone();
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
                let Some(written) = saved else {
                    return Vec::new();
                };
                let is_open = self.view().open_thread() == Some(&thread_id);
                let edit = self.pending_messages.edit.as_mut();
                // Another edit goes on from what this one wrote.
                let then = match edit.filter(|edit| is_open && edit.id == item_id) {
                    Some(edit) => {
                        edit.held = Held::Asked;
                        edit.is_unsaved = true;
                        Then::Edit
                    }
                    None => Then::Send(written.clone()),
                };
                let queued = self.queued_ids(&thread_id);
                let effect = self.take_back_from(Withdrawal {
                    thread_id,
                    id: item_id,
                    original: written,
                    queued,
                    then,
                });
                return effect.into_iter().collect();
            }
            (RequestBody::ThreadQueueCancel { thread_id, item_id }, _) if is_gone => {
                let queued = self.queued_ids(&thread_id);
                let effect = self.take_back_from(Withdrawal {
                    thread_id,
                    id: item_id,
                    original: Written::default(),
                    queued,
                    then: Then::Cancel,
                });
                return effect.into_iter().collect();
            }
            (RequestBody::ThreadQueueSendNow { .. }, _) if is_gone => {
                self.inform("It has been sent already".to_owned());
            }
            (RequestBody::ThreadQueueEdit { thread_id, .. }, Outcome::Error(error)) => {
                if let Some(written) = saved {
                    if let Some(thread) = self.thread.as_mut().filter(|it| it.id == thread_id) {
                        thread.forget_sent(&written.text);
                    }
                    self.put_in_draft(thread_id, written);
                }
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
        let Withdrawal {
            original,
            queued,
            then,
            ..
        } = self.pending_messages.withdrawals.remove(at);
        let is_open = self.view().open_thread() == Some(thread_id);
        let refusal = match outcome {
            Outcome::Result(ResponseBody::ThreadMessageWithdrawn {
                outcome: WithdrawalOutcome::Withdrawn,
            }) => {
                if is_open {
                    self.forget_sent_message(&original.text);
                }
                // A Stop may have been first, which has put it back in the queue.
                let copy = self.put_back_as(thread_id, &original.text, &queued);
                match (then, copy) {
                    (Then::Edit, copy) => {
                        if let Some(edit) = &mut self.pending_messages.edit {
                            match copy {
                                Some(copy) => edit.follow_into_queue(copy, original),
                                None => edit.held = Held::Here,
                            }
                        }
                    }
                    (Then::Send(written), Some(copy)) => {
                        let thread_id = thread_id.clone();
                        return Some(self.save_in_queue(thread_id, copy, &original, written));
                    }
                    (Then::Send(written), None) => {
                        return Some(self.send_again(thread_id.clone(), written));
                    }
                    (Then::Cancel | Then::Nothing, Some(copy)) => {
                        return Some(Effect::Request(RequestBody::ThreadQueueCancel {
                            thread_id: thread_id.clone(),
                            item_id: copy,
                        }));
                    }
                    (Then::Cancel, None) => self.inform("Cancelled the message".to_owned()),
                    (Then::Nothing, None) => {}
                }
                return None;
            }
            Outcome::Result(_) => None,
            Outcome::Error(error) => Some(error.message),
        };
        // It stays as it is, and what was written in its place is kept.
        let is_kept = match then {
            Then::Edit => self.end_edit_too_late(),
            Then::Send(written) => {
                self.put_in_draft(thread_id.clone(), written);
                true
            }
            Then::Cancel | Then::Nothing => false,
        };
        match refusal {
            Some(refusal) => self.fail(format!("{refusal}{}", kept_text(is_kept))),
            None => {
                if is_open {
                    self.say_too_late(id, original);
                }
                self.inform(too_late_text(is_kept));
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

    /// Takes back the message that is edited once that has changed it, or keeps the edit as the Draft
    /// if it is too late for that.
    fn follow_edited(&mut self) -> Option<Effect> {
        let place = place_of_edited(&self.pending_now());
        let edit = self.pending_messages.edit.as_mut()?;
        edit.at = place.unwrap_or(edit.at);
        if matches!(edit.held, Held::Asked | Held::Here) {
            return None;
        }
        let thread = self.thread.as_ref()?;
        let item = thread.items.get(&edit.id)?;
        if item.turn_id.is_some() {
            let (id, original) = (edit.id.clone(), edit.original.clone());
            let is_kept = self.end_edit_too_late();
            if is_kept {
                // An earlier edit that comes back is a part of this one.
                self.pending_messages.supersede_saves(&id);
            }
            self.say_too_late(&id, original);
            self.inform(too_late_text(is_kept));
            return None;
        }
        edit.held = Held::Sent;
        if let ItemKind::UserMessage {
            withdrawn: true, ..
        } = item.kind
        {
            let (text, queued) = (edit.original.text.clone(), edit.queued.clone());
            let thread_id = thread.id.clone();
            // The queue may say so a little later.
            let copy = self.put_back_as(&thread_id, &text, &queued)?;
            let edit = self.pending_messages.edit.as_mut()?;
            edit.follow_into_queue(copy, edit.original.clone());
            return None;
        }
        if !edit.is_changed() {
            return None;
        }
        edit.held = Held::Asked;
        let mut saving = self.pending_messages.saving.iter();
        edit.is_unsaved |= saving.any(|(body, _)| is_edit_of(body, &edit.id));
        let withdrawal = Withdrawal {
            thread_id: thread.id.clone(),
            id: edit.id.clone(),
            original: edit.original.clone(),
            queued: edit.queued.clone(),
            then: Then::Edit,
        };
        self.take_back_from(withdrawal)
    }

    /// Keeps the focus on the selected message under its new id, or on the one in its place. Without
    /// any left, the composer gets it.
    pub(super) fn follow_selected(&mut self) {
        if self.focus != Focus::Pending {
            self.pending_messages.selected = None;
            return;
        }
        let messages = self.pending_now();
        let Some(selected) = self.pending_messages.selected.clone() else {
            return self.set_focus(Focus::Composer);
        };
        let item = self
            .thread
            .as_ref()
            .and_then(|it| it.items.get(&selected.id));
        let is_read = item.is_some_and(|item| item.turn_id.is_some());
        let last = messages.len().checked_sub(1);
        let at = match (self.selected_at(&messages), last) {
            (Some(at), _) => at,
            (None, None) => return self.set_focus(Focus::Composer),
            (None, Some(last)) if is_read || selected.is_cancelled => selected.at.min(last),
            // It is on its way from the queue into the log, or back. Until it is there, no key acts
            // on another one.
            (None, Some(_)) => return,
        };
        let message = &messages[at];
        self.pending_messages.selected = Some(Selected {
            is_cancelled: selected.is_cancelled && message.id == selected.id,
            id: message.id.clone(),
            text: message.text.clone(),
            at,
        });
    }
}

/// What the bottom bar adds where an edit `is_kept` though its message stays as it is.
fn kept_text(is_kept: bool) -> &'static str {
    if is_kept {
        "; your edit is in the Draft"
    } else {
        ""
    }
}

fn too_late_text(is_kept: bool) -> String {
    format!(
        "The agent had read the message already{}",
        kept_text(is_kept)
    )
}
