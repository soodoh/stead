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

/// What the Harness's live capabilities let the user do with a running Subagent, by their names in
/// `stead-harness`.
const STOP: &str = "stop_subagent";
const BACKGROUND: &str = "background_subagent";
const STEER: &str = "steer_subagent";

/// The Subagent whose View shows.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OpenSubagent<'a> {
    pub(crate) id: &'a SubagentId,
    pub(crate) description: &'a str,
    harness_ids: &'a [HarnessSubagentId],
    status: ItemStatus,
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
        format!("Pass this message on to the Subagent \"{name}\"{ids}:\n\n{text}")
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

    /// Stops the Subagent, moves it to the background or writes to it, if that is offered.
    pub(super) fn control_subagent(&mut self, action: Action) -> Option<Effect> {
        let thread_id = self.thread.as_ref()?.id.clone();
        let subagent = self.view().open_subagent()?;
        let subagent_id = subagent.id.clone();
        let (body, told) = match action {
            Action::StopSubagent if subagent.controls.stop => (
                RequestBody::SubagentStop {
                    thread_id,
                    subagent_id,
                },
                "Stopping the Subagent",
            ),
            Action::BackgroundSubagent if subagent.controls.background => (
                RequestBody::SubagentBackground {
                    thread_id,
                    subagent_id,
                },
                "Moving the Subagent to the background",
            ),
            Action::SteerSubagent if subagent.controls.steer => {
                self.set_focus(Focus::Composer);
                return None;
            }
            action => {
                let why = match action {
                    Action::StopSubagent => "This Subagent can't be stopped",
                    Action::BackgroundSubagent => "This Subagent can't be moved to the background",
                    _ => "This Subagent can't be steered, but its parent can pass a message on",
                };
                self.inform(why.to_owned());
                return None;
            }
        };
        self.inform(told.to_owned());
        Some(Effect::Request(body))
    }

    /// Sends what was written in the Subagent View.
    pub(super) fn send_to_subagent(&mut self, text: String) -> Option<Effect> {
        let view = self.composer_view()?;
        let subagent = self.view().open_subagent()?;
        let thread_id = view.0.clone();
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
            let body = RequestBody::ThreadSend { thread_id, text };
            (body, Some("Sent to the Thread, to pass on"))
        };
        if let Some(told) = told {
            self.inform(told.to_owned());
        } else if let Some(thread) = &mut self.thread {
            thread.reading_mut().scroll = 0;
        }
        self.subagent_messages.push((body.clone(), view, text));
        Some(Effect::Request(body))
    }

    /// The Thread and the item of the Subagent whose composer shows, if one's does.
    fn composer_view(&self) -> Option<(ThreadId, ItemId)> {
        let thread = self.thread.as_ref()?;
        let subagent = thread.subagents.last()?;
        Some((thread.id.clone(), subagent.item.clone()))
    }

    /// The composer that shows.
    pub(super) fn shown_composer(&self) -> &Composer {
        match self.composer_view() {
            Some(view) => {
                let written = self.subagent_composers.get(&view);
                written.unwrap_or(&self.no_composer)
            }
            None => &self.composer,
        }
    }

    pub(super) fn composer_mut(&mut self) -> &mut Composer {
        match self.composer_view() {
            Some(view) => self.subagent_composers.entry(view).or_default(),
            None => &mut self.composer,
        }
    }
}
