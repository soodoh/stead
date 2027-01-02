//! The Subagent View: what one Subagent does, with a composer that writes to it. It is open over
//! the Thread's conversation, or over the View of the Subagent that started it.
//!
//! A Harness that takes a message for a running Subagent gets it from Steady. Otherwise the parent
//! Thread is asked to pass it on.

use stead_protocol::request::RequestBody;
use stead_protocol::thread_log::{
    HarnessSubagentId, Item, ItemId, ItemKind, ItemStatus, SubagentId, ThreadId,
};

use super::open_thread::{Reading, SubagentReading};
use super::{App, Effect, Focus, ViewState};
use crate::composer::Composer;
use crate::keymap::{Action, Context};
use crate::render::folding::{BlockId, Folds, Level, has_ended, is_within};
use crate::text::one_line;

/// What a Subagent View's composer and messages are known by: the Thread, and the item that
/// started the Subagent.
pub(super) type ComposerKey = (ThreadId, ItemId);

/// What the Harness's live capabilities let the user do with a running Subagent, by their names in
/// `stead-harness`.
pub(super) const STOP: &str = "stop_subagent";
const BACKGROUND: &str = "background_subagent";
const STEER: &str = "steer_subagent";

/// How the message starts that asks the parent to pass another one on.
pub(super) const RELAY: &str = "Pass this message on to the Subagent \"";

/// The Subagent whose View shows.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OpenSubagent<'a> {
    pub(crate) id: &'a SubagentId,
    pub(crate) description: &'a str,
    harness_ids: &'a [HarnessSubagentId],
    pub(crate) status: ItemStatus,
    pub(crate) controls: Controls,
}

/// What can be done with it now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Controls {
    pub(crate) stop: bool,
    pub(crate) background: bool,
    pub(crate) steer: bool,
}

impl OpenSubagent<'_> {
    pub(crate) fn status_name(&self) -> &'static str {
        match self.status {
            ItemStatus::Pending => "starting",
            ItemStatus::InProgress => "running",
            ItemStatus::Completed => "done",
            ItemStatus::Failed => "failed",
            ItemStatus::Stopped => "stopped",
        }
    }

    /// The keys of what can be done in the View, with shorter words where there is less room.
    pub(crate) fn hint(&self, view: &ViewState<'_>, is_tight: bool) -> String {
        let controls = self.controls;
        let offered = [
            (controls.stop, Action::StopSubagent, "stop"),
            (
                controls.background,
                Action::BackgroundSubagent,
                if is_tight { "bg" } else { "background" },
            ),
            (controls.steer, Action::SteerSubagent, "steer"),
            (true, Action::LeaveSubagent, "back"),
        ];
        let hints = offered
            .into_iter()
            .filter_map(|(is_offered, action, what)| {
                let key = view.loaded.keymap.key_for(Context::Conversation, action)?;
                is_offered.then(|| format!("{key} {what}"))
            });
        hints.collect::<Vec<_>>().join(" · ")
    }

    /// The message that asks the parent to pass `text` on to it.
    fn relayed(&self, text: &str) -> String {
        let name = one_line(self.description.trim());
        let ids: Vec<String> = self.harness_ids.iter().map(ToString::to_string).collect();
        let ids = if ids.is_empty() {
            String::new()
        } else {
            format!(" ({})", ids.join(", "))
        };
        format!("{RELAY}{name}\"{ids}:\n\n{text}")
    }
}

impl<'a> ViewState<'a> {
    pub(crate) fn open_subagent(&self) -> Option<OpenSubagent<'a>> {
        let item = self.items.get(self.subagent?)?;
        let ItemKind::SubagentStarted {
            subagent_id,
            description,
            harness_ids,
            status,
            ..
        } = &item.kind
        else {
            return None;
        };
        let thread = self.open_thread().and_then(|id| self.index.thread(id));
        let can = |capability: &str| {
            let capabilities = thread.map(|thread| thread.capabilities.iter());
            !has_ended(*status)
                && capabilities
                    .into_iter()
                    .flatten()
                    .any(|it| it == capability)
        };
        Some(OpenSubagent {
            id: subagent_id,
            description,
            harness_ids,
            status: *status,
            controls: Controls {
                stop: can(STOP),
                background: can(BACKGROUND),
                steer: can(STEER),
            },
        })
    }

    /// The items that the View that shows has: all of them, or the Subagent's.
    pub(crate) fn view_items(&self) -> impl Iterator<Item = &'a Item> {
        let items = self.items.as_slice();
        let subagent = self.open_subagent().map(|it| it.id);
        let starts = subagent.map(|_| {
            let starts = items.iter().filter_map(|item| match &item.kind {
                ItemKind::SubagentStarted { subagent_id, .. } => Some((subagent_id, item)),
                _ => None,
            });
            starts.collect()
        });
        items.iter().filter(move |item| {
            let is_in = |subagent| is_within(item, subagent, starts.as_ref().expect("collected"));
            subagent.is_none_or(is_in)
        })
    }
}

impl App {
    /// Opens the View of the Subagent whose block this is.
    pub(super) fn open_subagent(&mut self, block: BlockId) {
        self.put_cursor_on(block.clone());
        // Scrolled up, the View that is left keeps its place.
        let row = self.row_of(&block).filter(|_| self.view().scroll > 0);
        self.close_find();
        if let Some(thread) = &mut self.thread {
            let folds = Folds::that_saw_end(thread.reading().folds.ended.clone());
            thread.subagents.push(SubagentReading {
                item: block.item,
                row,
                reading: Reading {
                    folds,
                    ..Reading::default()
                },
            });
        }
    }

    pub(super) fn leave_subagent(&mut self) {
        let Some(left) = self.thread.as_mut().and_then(|it| it.subagents.pop()) else {
            return;
        };
        let level = Level::Item;
        let block = BlockId {
            level,
            item: left.item,
        };
        if let Some(row) = left.row {
            self.keep(&[(block.clone(), row)]);
        }
        self.set_cursor(Some(block));
        self.set_focus(Focus::Conversation);
    }

    /// How many Subagent Views are open over the conversation.
    pub(super) fn subagent_views(&self) -> usize {
        let thread = self.thread.as_ref();
        thread.map_or(0, |thread| thread.subagents.len())
    }

    /// Says that a Subagent View closed by itself. What is typed next mustn't go on into the
    /// composer that shows now, which is another's.
    pub(super) fn lose_subagent_view(&mut self) {
        if self.focus == Focus::Composer {
            self.set_focus(Focus::Conversation);
        }
        self.inform("The Subagent View closed: its Subagent isn't loaded any more".to_owned());
    }

    /// Stops the Subagent, moves it to the background or writes to it, if that is offered.
    pub(super) fn control_subagent(&mut self, action: Action) -> Option<Effect> {
        let thread_id = self.thread.as_ref()?.id.clone();
        let subagent = self.view().open_subagent()?;
        let subagent_id = subagent.id.clone();
        let controls = subagent.controls;
        // What to ask of Steady, or why not.
        let asked = match action {
            Action::StopSubagent => controls
                .stop
                .then(|| {
                    let body = RequestBody::SubagentStop {
                        thread_id,
                        subagent_id,
                    };
                    (body, "Stopping the Subagent")
                })
                .ok_or("This Subagent can't be stopped"),
            Action::BackgroundSubagent => controls
                .background
                .then(|| {
                    let body = RequestBody::SubagentBackground {
                        thread_id,
                        subagent_id,
                    };
                    (body, "Moving the Subagent to the background")
                })
                .ok_or("This Subagent can't be moved to the background"),
            // Steering is writing to it.
            _ if controls.steer => {
                self.set_focus(Focus::Composer);
                return None;
            }
            _ => Err("This Subagent can't be steered, but its parent can pass a message on"),
        };
        let (body, told) = match asked {
            Ok(asked) => asked,
            Err(why) => {
                self.inform(why.to_owned());
                return None;
            }
        };
        self.inform(told.to_owned());
        Some(Effect::Request(body))
    }

    /// Sends what was written in the Subagent View.
    pub(super) fn send_to_subagent(&mut self, text: String) -> Option<Effect> {
        let key = self.composer_key()?;
        let subagent = self.view().open_subagent()?;
        let thread_id = key.0.clone();
        let (body, told) = if subagent.controls.steer {
            let subagent_id = subagent.id.clone();
            let text = text.clone();
            let body = RequestBody::SubagentSteer {
                thread_id,
                subagent_id,
                text,
            };
            (body, None)
        } else {
            let text = subagent.relayed(&text);
            let body = RequestBody::ThreadSend {
                thread_id,
                text,
                follow_up: None,
                attachments: Vec::new(),
            };
            (body, Some("Sent to the Thread, to pass on"))
        };
        if let Some(told) = told {
            self.inform(told.to_owned());
        } else if let Some(thread) = &mut self.thread {
            thread.reading_mut().scroll = 0;
        }
        self.subagent_messages.push((body.clone(), key, text));
        Some(Effect::Request(body))
    }

    /// The Thread and the item of the Subagent whose composer shows, if one's does.
    fn composer_key(&self) -> Option<ComposerKey> {
        let thread = self.thread.as_ref()?;
        let subagent = thread.subagents.last()?;
        Some((thread.id.clone(), subagent.item.clone()))
    }

    /// The composer that shows.
    pub(super) fn shown_composer(&self) -> &Composer {
        match self.composer_key() {
            Some(key) => {
                let written = self.subagent_composers.get(&key);
                written.unwrap_or(&self.no_composer)
            }
            None => self
                .pending_messages
                .composer()
                .or_else(|| self.question_composer())
                .unwrap_or(&self.composer),
        }
    }

    pub(super) fn composer_mut(&mut self) -> &mut Composer {
        if let Some(key) = self.composer_key() {
            return self.subagent_composers.entry(key).or_default();
        }
        if self.pending_messages.composer().is_some() {
            return self.pending_messages.composer_mut().expect("checked Some");
        }
        if self.question_composer().is_some() {
            return self.question_composer_mut().expect("checked Some");
        }
        &mut self.composer
    }
}
