//! How the open Thread arranges its Terminals: the layout that Steady shares with every Device, and
//! what this one keeps for itself.
//!
//! An edit shows at once. Steady then gets the new document with the revision that it started from.
//! If another Device's edit came first, Steady answers with the newer document instead, and the
//! operation is applied to that and sent again. One that no longer applies is dropped, and the
//! user isn't told.

use std::collections::BTreeMap;

use stead_protocol::layout::{LayoutOp, LayoutRefusal, Reapplied, SplitDirection, ThreadLayout};
use stead_protocol::project::ProjectId;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::terminal::{TerminalId, TerminalOpen, TerminalOpenPlacement};
use stead_protocol::thread_log::ThreadId;

use super::index::Index;
use super::tabs::{AwaitedPane, CONVERSATION, why_not_opened};
use super::{App, Effect, Focus, Memory, ViewState};
use crate::config::{TerminalPanel, ThreadPanes};
use crate::geometry::Pane;
use crate::keymap::Action;
use crate::render;

/// The layouts that are ahead of the ones in the Environment index: this client has edited them.
#[derive(Debug, Default)]
pub(crate) struct Layouts {
    edited: BTreeMap<ThreadId, EditedLayout>,
}

/// A layout with edits that Steady hasn't stored, or that the index doesn't have yet.
#[derive(Debug)]
struct EditedLayout {
    project_id: ProjectId,
    /// The newest document that Steady is known to have stored.
    stored: ThreadLayout,
    /// What it doesn't have yet, in order.
    operations: Vec<LayoutOp>,
    /// The request that is out. There is one at a time, since each starts from what the one before
    /// it led to.
    sent: Option<SentEdit>,
    /// `stored` after the operations.
    shown: ThreadLayout,
}

#[derive(Debug)]
struct SentEdit {
    /// The new document, with the revision that it started from.
    layout: ThreadLayout,
    /// How many of the operations are in it that aren't known to be stored.
    operations: usize,
}

impl Layouts {
    /// How a Thread arranges its Terminals, with what this client has changed.
    pub(crate) fn get<'a>(&'a self, index: &'a Index, id: &ThreadId) -> Option<&'a ThreadLayout> {
        match self.edited.get(id) {
            Some(edited) => Some(&edited.shown),
            None => index.layout(id).map(|(_, layout)| layout),
        }
    }

    /// The Terminal in the conversation's Pane of a Thread, if it has one and shows it.
    pub(super) fn conversation_pane<'a>(
        &'a self,
        index: &'a Index,
        id: &ThreadId,
    ) -> Option<&'a TerminalId> {
        let pane = self.get(index, id)?.conversation_pane.as_ref()?;
        pane.visible.then_some(&pane.terminal)
    }

    /// Makes an edit, which shows from here on. Returns the request to send, unless one is out
    /// already or nothing changes.
    fn edit(
        &mut self,
        index: &Index,
        id: &ThreadId,
        operation: LayoutOp,
    ) -> Result<Option<RequestBody>, LayoutRefusal> {
        let Some(layout) = self.get(index, id) else {
            return Ok(None);
        };
        let shown = operation.apply(layout)?;
        if shown == *layout {
            return Ok(None);
        }
        if !self.edited.contains_key(id) {
            let Some((project_id, stored)) = index.layout(id) else {
                return Ok(None);
            };
            let edited = EditedLayout {
                project_id: ProjectId::new(project_id),
                stored: stored.clone(),
                operations: Vec::new(),
                sent: None,
                shown: stored.clone(),
            };
            self.edited.insert(id.clone(), edited);
        }
        let edited = self.edited.get_mut(id);
        Ok(edited.and_then(|edited| {
            edited.operations.push(operation);
            edited.shown = shown;
            edited.next_request(id)
        }))
    }

    /// Takes Steady's answer to the request that is out for this Thread, and returns the next one.
    /// A refusal that the user should know of is an error.
    fn answered(
        &mut self,
        id: &ThreadId,
        outcome: Outcome,
    ) -> (Option<RequestBody>, Option<RequestError>) {
        let Some(edited) = self.edited.get_mut(id) else {
            // The Thread has gone, or is no longer open.
            return (None, None);
        };
        let Some(sent) = edited.sent.take() else {
            return (None, None);
        };
        let mut refusal = None;
        match outcome {
            Outcome::Result(ResponseBody::OpenItemsLayoutEdited { revision }) => {
                edited.operations.drain(..sent.operations);
                // The index may have told of a later edit already.
                if revision > edited.stored.revision {
                    edited.stored = sent.layout;
                    edited.stored.revision = revision;
                }
            }
            Outcome::Result(ResponseBody::OpenItemsLayoutConflict { latest }) => {
                // An answer that was recorded before a reconnect may be older than the index.
                if latest.revision > edited.stored.revision {
                    edited.stored = *latest;
                }
            }
            Outcome::Result(_) => {
                edited.operations.drain(..sent.operations);
            }
            Outcome::Error(error) => {
                edited.operations.drain(..sent.operations);
                refusal = Some(error);
            }
        }
        let next = edited.next_request(id);
        edited.show();
        (next, refusal)
    }

    /// Takes over what the index says now. In a snapshot, which `is_whole`, it is what Steady has.
    /// A single change may be older than Steady's last answer.
    fn index_changed(&mut self, index: &Index, is_whole: bool) {
        self.edited.retain(|id, edited| {
            let Some((project_id, layout)) = index.layout(id) else {
                return false;
            };
            if layout.revision < edited.stored.revision && !is_whole {
                return true;
            }
            edited.project_id = ProjectId::new(project_id);
            edited.stored = layout.clone();
            // It may be what was sent, before the answer that says so.
            if let Some(sent) = &mut edited.sent
                && layout.revision == sent.layout.revision + 1
                && is_same(layout, &sent.layout)
            {
                edited.operations.drain(..sent.operations);
                sent.operations = 0;
            }
            edited.show();
            edited.sent.is_some() || !edited.operations.is_empty()
        });
    }
}

impl EditedLayout {
    /// Applies the operations to what is stored. Those that no longer apply, or change nothing,
    /// are dropped here. Returns the request for what is left.
    fn next_request(&mut self, id: &ThreadId) -> Option<RequestBody> {
        if self.sent.is_some() {
            return None;
        }
        let mut layout = self.stored.clone();
        self.operations.retain(|operation| {
            let Reapplied::Changed(next) = operation.reapply(&layout) else {
                return false;
            };
            layout = next;
            true
        });
        if layout == self.stored {
            self.operations.clear();
            return None;
        }
        self.sent = Some(SentEdit {
            layout: layout.clone(),
            operations: self.operations.len(),
        });
        Some(RequestBody::OpenItemsLayoutEdit {
            project_id: self.project_id.clone(),
            thread_id: id.clone(),
            base_revision: self.stored.revision,
            layout: Box::new(layout),
        })
    }

    fn show(&mut self) {
        let mut shown = self.stored.clone();
        for operation in &self.operations {
            if let Ok(next) = operation.apply(&shown) {
                shown = next;
            }
        }
        self.shown = shown;
    }
}

/// Whether two documents are the same but for their revisions.
fn is_same(one: &ThreadLayout, other: &ThreadLayout) -> bool {
    let mut other = other.clone();
    other.revision = one.revision;
    *one == other
}

impl<'a> ViewState<'a> {
    /// How the open Thread arranges its Terminals, if it is known.
    pub(crate) fn layout(&self) -> Option<&'a ThreadLayout> {
        self.layouts.get(self.index, self.open_thread()?)
    }

    /// The Terminal in the conversation's Pane, if the open Thread has one and shows it.
    pub(crate) fn conversation_pane(&self) -> Option<&'a TerminalId> {
        self.layouts
            .conversation_pane(self.index, self.open_thread()?)
    }

    /// Where the conversation's Pane goes from the conversation, on this Device.
    pub(crate) fn conversation_side(&self) -> SplitDirection {
        self.chosen_side()
            .unwrap_or(match self.loaded.config.terminal.panel {
                TerminalPanel::Right => SplitDirection::Beside,
                TerminalPanel::Bottom | TerminalPanel::Full => SplitDirection::Below,
            })
    }

    /// What this Device keeps of the open Thread's Panes, if there is anything.
    pub(super) fn thread_panes(&self) -> Option<&'a ThreadPanes> {
        self.remembered.thread_panes.get(self.open_thread()?)
    }

    /// The side that the user has chosen for the open Thread.
    fn chosen_side(&self) -> Option<SplitDirection> {
        self.thread_panes()?.conversation_side
    }

    /// Whether one Pane of the open Tab covers all of it, the one that has the focus. A narrow screen
    /// has room for no more.
    pub(crate) fn shows_one_pane(&self, is_narrow: bool) -> bool {
        let is_full = self.loaded.config.terminal.panel == TerminalPanel::Full;
        let is_full = is_full && self.chosen_side().is_none() && self.tab_id().is_none();
        is_narrow || is_full || self.is_zoomed()
    }

    /// The Pane of the open Tab that has the focus, or had it last while something else, such as the
    /// sidebar, has it.
    pub(crate) fn focused_pane(&self) -> Pane {
        if self.tab_id().is_some() {
            let focused = self.focused_in_tab();
            return focused.map_or(Pane::Placeholder, |id| Pane::Terminal(id.clone()));
        }
        let last = || self.thread_panes()?.conversation.focused.as_ref();
        let pane = self
            .conversation_pane()
            .map(|id| Pane::Terminal(id.clone()));
        let has_pane = match self.focus {
            Focus::Terminal => true,
            Focus::Composer | Focus::Conversation | Focus::Placeholder => false,
            Focus::Sidebar | Focus::Panel | Focus::Page => last() == pane.as_ref(),
        };
        pane.filter(|_| has_pane).unwrap_or(Pane::Conversation)
    }
}

impl App {
    /// Edits the open Thread's layout, which shows at once.
    pub(super) fn edit_layout(&mut self, operation: LayoutOp) -> Option<Effect> {
        let id = self.thread.as_ref()?.id.clone();
        let mut request = Ok(None);
        self.in_place(|app| request = app.layouts.edit(&app.index, &id, operation));
        match request {
            Ok(request) => request.map(Effect::Request),
            // It is as far as it goes.
            Err(LayoutRefusal::AtEdge(_)) => None,
            Err(refusal) => {
                self.fail(refusal.to_string());
                None
            }
        }
    }

    /// Takes Steady's answer to a layout edit.
    pub(super) fn layout_answered(&mut self, id: &ThreadId, outcome: Outcome) -> Vec<Effect> {
        let mut answer = (None, None);
        self.in_place(|app| answer = app.layouts.answered(id, outcome));
        let (next, refusal) = answer;
        if let Some(refusal) = refusal {
            self.fail(refusal.message);
        }
        next.into_iter().map(Effect::Request).collect()
    }

    /// Takes over what the index says of layouts, all of which may have changed if it `is_whole`.
    pub(super) fn layouts_changed(&mut self, is_whole: bool) {
        self.layouts.index_changed(&self.index, is_whole);
        let has_pane = self.view().conversation_pane().is_some();
        let open = self.thread.as_ref().map(|thread| &thread.id);
        if has_pane
            && let Some(AwaitedPane::Conversation(id)) = &self.awaited_pane
            && Some(id) == open
        {
            self.focus_in(Focus::Terminal, CONVERSATION.clone());
            // Whatever it says, there is a Terminal now.
            self.notice = None;
        }
        self.go_to_opened();
    }

    /// Shows the conversation's terminal Pane, or hides it. Where it covers the conversation, this
    /// goes from the one to the other instead, and other Devices go on showing it.
    pub(super) fn toggle_terminal_pane(&mut self) -> Vec<Effect> {
        let view = self.view();
        if !render::shows_terminal_pane(&view, self.size) {
            return self.show_terminal_pane();
        }
        if view.shows_one_pane(render::is_narrow(self.size)) {
            self.set_focus(self.main_region());
            return Vec::new();
        }
        let hide = LayoutOp::ShowConversationPane { visible: false };
        let request = self.edit_layout(hide);
        if self.focus == Focus::Terminal {
            self.set_focus(self.main_region());
        }
        request.into_iter().collect()
    }

    /// Splits the focused Pane of a terminal Tab. In the conversation's, this shows its terminal Pane
    /// on this side, and remembers that for the Thread. That Pane itself doesn't split.
    pub(super) fn split(&mut self, side: SplitDirection) -> Vec<Effect> {
        if self.view().tab_id().is_some() {
            return self.split_pane(side).into_iter().collect();
        }
        if self.focus == Focus::Terminal {
            let keymap = &self.loaded.keymap;
            let key = keymap.key_for(self.context(), Action::MovePaneToNewTab);
            self.inform(match key {
                Some(key) => format!("Can't split here: {key} moves it to a Tab"),
                None => "Can't split here: move it to a Tab first".to_owned(),
            });
            return Vec::new();
        }
        let mut effects = Vec::new();
        if let Some(thread) = &self.thread
            && self.view().chosen_side() != Some(side)
        {
            let thread_id = thread.id.clone();
            self.in_place(|app| {
                effects.push(app.remember(Memory::ConversationSide { thread_id, side }));
            });
        }
        effects.extend(self.show_terminal_pane());
        effects
    }

    /// Whether a Thread's conversation has a Terminal, hidden or not.
    fn has_conversation_pane(&self, id: &ThreadId) -> bool {
        let layout = self.layouts.get(&self.index, id);
        layout.is_some_and(|layout| layout.conversation_pane.is_some())
    }

    /// Shows the conversation's terminal Pane and gives it the focus. The first time, that opens a
    /// shell in it, where the Thread runs.
    fn show_terminal_pane(&mut self) -> Vec<Effect> {
        let Some(thread) = &self.thread else {
            self.inform("There is no Thread here for a Terminal".to_owned());
            return Vec::new();
        };
        let thread_id = thread.id.clone();
        if self.has_conversation_pane(&thread_id) {
            let show = LayoutOp::ShowConversationPane { visible: true };
            let request = self.edit_layout(show);
            self.focus_in(Focus::Terminal, CONVERSATION.clone());
            return request.into_iter().collect();
        }
        self.awaited_pane = Some(AwaitedPane::Conversation(thread_id.clone()));
        let open = RequestBody::TerminalOpen(Box::new(TerminalOpen {
            thread_id: Some(thread_id),
            placement: Some(TerminalOpenPlacement::ConversationPane),
            ..TerminalOpen::default()
        }));
        self.ask_once(open).into_iter().collect()
    }

    /// Takes Steady's refusal to open a Terminal in the conversation's Pane.
    pub(super) fn pane_refused(&mut self, id: &ThreadId, error: RequestError) -> Vec<Effect> {
        let is_awaited = matches!(
            &self.awaited_pane,
            Some(AwaitedPane::Conversation(awaited)) if awaited == id
        );
        let has_pane = self.has_conversation_pane(id);
        // Another Device has opened one meanwhile, which does as well.
        let is_taken = error.code == ErrorCode::InvalidPlacement;
        if is_taken && has_pane {
            return if is_awaited && self.view().open_thread() == Some(id) {
                self.show_terminal_pane()
            } else {
                Vec::new()
            };
        }
        // The index may be about to tell of that one.
        if is_awaited && !is_taken {
            self.awaited_pane = None;
        }
        self.fail(why_not_opened(error));
        Vec::new()
    }

    /// Remembers which Tab is open and which of its Panes has the focus, once that is another one.
    pub(super) fn remember_focused_pane(&mut self) -> Option<Effect> {
        let thread_id = self.thread.as_ref()?.id.clone();
        let view = self.view();
        let (tab, pane) = (view.tab_id().cloned(), view.focused_pane());
        if matches!(self.focus, Focus::Sidebar | Focus::Panel | Focus::Page) {
            return None;
        }
        let remembered = self.state.thread_panes.get(&thread_id);
        let is_same = match remembered {
            None => tab.is_none() && pane == Pane::Conversation,
            Some(panes) => {
                let last = match &tab {
                    None => panes
                        .conversation
                        .focused
                        .as_ref()
                        .or(Some(&Pane::Conversation)),
                    Some(id) => panes.tabs.get(id).and_then(|panes| panes.focused.as_ref()),
                };
                panes.active_tab == tab && last == Some(&pane)
            }
        };
        (!is_same).then(|| {
            self.remember(Memory::PaneFocused {
                thread_id,
                tab,
                pane,
            })
        })
    }
}
