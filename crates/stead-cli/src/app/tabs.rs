//! The open Thread's Tabs: which one is open, which of its Panes has the focus, and what the keys for
//! Tabs and Panes do.
//!
//! The layout says which Tabs and Panes there are, and any Device may change it. Which Tab is open
//! and which Pane has the focus are this Device's own, so they are followed up after each input: a
//! Tab or Pane that has gone gives way to another.

use stead_protocol::layout::{
    LayoutOp, MoveDirection, SplitDirection, Tab, TabId, TabKind, ThreadLayout,
};
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::terminal::{NewTabPosition, TerminalId, TerminalOpen, TerminalOpenPlacement};
use stead_protocol::thread_log::ThreadId;

use super::navigation::step;
use super::{App, Effect, Focus, Memory, Popup, ViewState};
use crate::config::ThreadPanes;
use crate::geometry::{Direction, Neighbour, Pane};
use crate::render;
use crate::tab_title::{self, Shown};

/// What there is to say of a Tab of a kind that this `stead` doesn't know.
pub(crate) const NEEDS_NEWER: &str = "This Tab needs a newer stead";

/// The Tab that is open.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct OpenTab {
    /// Its id, or none for the conversation's.
    id: Option<TabId>,
    /// The Pane of a terminal Tab that the user has gone to. Without one, or once it has gone, it is
    /// the one that this Device remembers.
    pane: Option<TerminalId>,
}

/// The conversation's Tab.
pub(crate) static CONVERSATION: OpenTab = OpenTab {
    id: None,
    pane: None,
};

/// The Pane that gets the focus once Steady has opened its Terminal, unless the focus moves before
/// that.
#[derive(Debug)]
pub(crate) enum AwaitedPane {
    /// The one in the conversation of this Thread.
    Conversation(ThreadId),
    /// The one of the Terminal that this request opens.
    Opening(RequestBody),
    /// The one of this Terminal, which Steady has opened, but which isn't in the layout yet.
    Opened(TerminalId),
}

/// The Terminals of a Tab, in order. One of a kind that this `stead` doesn't know has none.
pub(super) fn terminals_in(tab: &Tab) -> Vec<&TerminalId> {
    match &tab.kind {
        TabKind::Terminal { root, .. } => root.panes().into_iter().map(|it| &it.pane).collect(),
        TabKind::Unknown { .. } => Vec::new(),
    }
}

pub(super) fn find<'a>(layout: &'a ThreadLayout, id: &TabId) -> Option<&'a Tab> {
    layout.tabs.iter().find(|tab| tab.id == *id)
}

/// The Terminal in the Pane of this terminal Tab that has the focus, or had it last. Without one
/// that is still there, it is the Tab's first.
fn focused_in<'a>(
    layout: &'a ThreadLayout,
    tab: &OpenTab,
    remembered: Option<&ThreadPanes>,
) -> Option<&'a TerminalId> {
    let id = tab.id.as_ref()?;
    let terminals = terminals_in(find(layout, id)?);
    let remembered = remembered.and_then(|panes| panes.tabs.get(id));
    let remembered = remembered
        .into_iter()
        .flat_map(|it| [&it.focused, &it.last]);
    let remembered = remembered.flatten().filter_map(|pane| match pane {
        Pane::Terminal(id) => Some(id),
        Pane::Conversation | Pane::Placeholder => None,
    });
    let mut wanted = tab.pane.iter().chain(remembered);
    let focused = wanted.find_map(|wanted| terminals.iter().find(|it| **it == wanted));
    focused.or(terminals.first()).copied()
}

impl<'a> ViewState<'a> {
    /// The id of the open Tab, or none for the conversation's.
    pub(crate) fn tab_id(&self) -> Option<&'a TabId> {
        self.tab.id.as_ref()
    }

    /// The Terminal of the open terminal Tab that has the focus, or had it last.
    pub(super) fn focused_in_tab(&self) -> Option<&'a TerminalId> {
        focused_in(self.layout()?, self.tab, self.thread_panes())
    }

    /// The Terminals of the open Tab that this Device may show.
    pub(super) fn terminals_of_tab(&self) -> Vec<&'a TerminalId> {
        match self.tab_id() {
            None => self.conversation_pane().into_iter().collect(),
            Some(id) => self.terminals_in_tab(id),
        }
    }

    /// The Terminals of this terminal Tab, if there is such a Tab.
    fn terminals_in_tab(&self, id: &TabId) -> Vec<&'a TerminalId> {
        let tab = self.layout().and_then(|layout| find(layout, id));
        tab.map(terminals_in).unwrap_or_default()
    }

    /// The Terminals of this Tab in which a program runs that closing it would end.
    pub(crate) fn running_in(&self, tab: &TabId) -> Vec<&'a TerminalId> {
        let terminals = self.terminals_in_tab(tab);
        let index = self.index;
        let is_running = |id: &&TerminalId| {
            let record = index.terminal(id);
            record.is_some_and(|record| record.is_running_program())
        };
        terminals.into_iter().filter(is_running).collect()
    }

    /// Whether the zoomed Pane is one of the open Tab's.
    pub(super) fn is_zoomed(&self) -> bool {
        match self.thread_panes().and_then(|panes| panes.zoomed.as_ref()) {
            Some(Pane::Conversation) => self.tab_id().is_none(),
            Some(Pane::Terminal(id)) => self.terminals_of_tab().contains(&id),
            Some(Pane::Placeholder) | None => false,
        }
    }

    /// Whether this Pane of the open Tab has the focus.
    pub(crate) fn has_focus(&self, pane: &Pane) -> bool {
        matches!(self.focus, Focus::Terminal | Focus::Placeholder) && self.focused_pane() == *pane
    }

    /// Whether the open Tab is of a kind that this `stead` doesn't know.
    pub(crate) fn is_on_unknown_tab(&self) -> bool {
        let tab = self.layout().zip(self.tab_id());
        let tab = tab.and_then(|(layout, id)| find(layout, id));
        tab.is_some_and(|tab| matches!(tab.kind, TabKind::Unknown { .. }))
    }

    /// What the bottom bar calls a Tab of the open Thread, or without one the conversation's, which
    /// is the first. `number` counts from 1.
    pub(crate) fn tab_title(&self, number: usize, tab: Option<&Tab>) -> String {
        let shown = match tab {
            None => {
                let thread = self.open_thread().and_then(|id| self.index.thread(id));
                let cwd = thread.map_or("", |thread| thread.cwd.as_str());
                Shown::Conversation { cwd }
            }
            Some(tab) => self.shown_in(tab),
        };
        tab_title::title(&self.loaded.config.tabs, number, shown, self.home)
    }

    /// What there is to say of a Tab: its name, and of the Terminal in the Pane that has the focus
    /// there, the program and the directory.
    fn shown_in(&self, tab: &'a Tab) -> Shown<'a> {
        let TabKind::Terminal { name, .. } = &tab.kind else {
            return Shown::Unknown;
        };
        let of = if self.tab_id() == Some(&tab.id) {
            self.tab.clone()
        } else {
            OpenTab::of(tab.id.clone())
        };
        let focused = self
            .layout()
            .and_then(|layout| focused_in(layout, &of, self.thread_panes()));
        let record = focused.and_then(|id| self.index.terminal(id));
        let program = record.and_then(|record| record.foreground_program.as_ref());
        Shown::Terminal {
            name: name.as_deref(),
            program: program.map(|program| program.name.as_str()),
            cwd: record.map_or("", |record| record.cwd.as_str()),
        }
    }
}

impl OpenTab {
    fn of(id: TabId) -> Self {
        Self {
            id: Some(id),
            pane: None,
        }
    }
}

impl App {
    /// The id of the open Tab, or none for the conversation's.
    pub(super) fn tab_id(&self) -> Option<&TabId> {
        self.tab.id.as_ref()
    }

    /// The Terminal of the open terminal Tab that has the focus, or had it last.
    pub(super) fn focused_in_tab(&self) -> Option<&TerminalId> {
        let id = &self.thread.as_ref()?.id;
        let layout = self.layouts.get(&self.index, id)?;
        focused_in(layout, &self.tab, self.state.thread_panes.get(id))
    }

    /// The Tab that the open Thread was left on, if it is still there.
    pub(super) fn remembered_tab(&self) -> OpenTab {
        let id = self.thread.as_ref().and_then(|thread| {
            let layout = self.layouts.get(&self.index, &thread.id)?;
            let active = self
                .state
                .thread_panes
                .get(&thread.id)?
                .active_tab
                .as_ref()?;
            find(layout, active).map(|tab| tab.id.clone())
        });
        OpenTab { id, pane: None }
    }

    /// The region that had the focus last in a Tab of the open Thread, or in the open page.
    fn last_region_in(&self, tab: &OpenTab) -> Focus {
        let mut view = self.view();
        view.tab = tab;
        // As if something else had the focus.
        view.focus = Focus::Sidebar;
        match view.focused_pane() {
            Pane::Terminal(_) => Focus::Terminal,
            Pane::Placeholder => Focus::Placeholder,
            Pane::Conversation => self.main_region(),
        }
    }

    /// The region of the main column that had the focus last.
    pub(super) fn last_region(&self) -> Focus {
        self.last_region_in(&self.tab)
    }

    /// The region that the open Tab gets the focus in. In the conversation's it is the composer,
    /// whatever had it last.
    pub(super) fn region_of_tab(&self) -> Focus {
        match self.tab.id {
            None => self.main_region(),
            Some(_) => self.last_region(),
        }
    }

    /// Opens a Tab, with the focus where it was last there.
    pub(super) fn open_tab(&mut self, id: Option<TabId>) {
        let tab = OpenTab { id, pane: None };
        let focus = self.last_region_in(&tab);
        self.focus_in(focus, tab);
    }

    /// Gives a Pane the focus, and opens its Tab.
    pub(super) fn focus_pane(&mut self, tab: Option<TabId>, pane: Pane) {
        if self.tab.id == tab && self.view().has_focus(&pane) {
            return;
        }
        match pane {
            Pane::Conversation => self.set_focus(Focus::Composer),
            Pane::Terminal(id) => {
                let pane = tab.is_some().then_some(id);
                self.focus_in(Focus::Terminal, OpenTab { id: tab, pane });
            }
            Pane::Placeholder => self.focus_in(
                Focus::Placeholder,
                OpenTab {
                    id: tab,
                    pane: None,
                },
            ),
        }
    }

    /// Gives a Pane of the open Tab the focus.
    pub(super) fn focus_pane_here(&mut self, pane: Pane) {
        self.focus_pane(self.tab.id.clone(), pane);
    }

    /// Moves the focus to the nearest Pane in this direction, which may be in the Tab beside. From
    /// outside the Tab, such as the sidebar, it goes back into it.
    pub(super) fn move_focus(&mut self, towards: Direction) {
        if self.thread.is_none() {
            return;
        }
        if matches!(self.focus, Focus::Sidebar | Focus::Panel) {
            return self.set_focus(self.last_region());
        }
        let next = render::neighbour(&self.view(), self.size, towards);
        if let Some(Neighbour { tab, pane }) = next {
            self.focus_pane(tab, pane);
        }
    }

    /// Opens the next Tab, or with `back` the one before, around the ends.
    pub(super) fn step_tab(&mut self, back: bool) {
        let Some(layout) = self.view().layout() else {
            return;
        };
        let others = layout.tabs.iter().map(|tab| Some(tab.id.clone()));
        let tabs: Vec<_> = std::iter::once(None).chain(others).collect();
        let at = tabs.iter().position(|id| *id == self.tab.id);
        if let Some(id) = step(&tabs, at, back)
            && id != self.tab.id
        {
            self.open_tab(id);
        }
    }

    /// Opens the Tab with this number, of which the conversation's is 1.
    pub(super) fn show_tab(&mut self, number: u8) {
        let Some(layout) = self.view().layout() else {
            return;
        };
        let id = match usize::from(number).checked_sub(2) {
            None => None,
            Some(at) => match layout.tabs.get(at) {
                Some(tab) => Some(tab.id.clone()),
                None => return self.inform(format!("There is no Tab {number}")),
            },
        };
        if id != self.tab.id || matches!(self.focus, Focus::Sidebar | Focus::Panel) {
            self.open_tab(id);
        }
    }

    /// Goes back into the open Tab from outside it, such as from the sidebar, and returns whether
    /// that was so.
    fn back_into_tab(&mut self) -> bool {
        let is_outside = matches!(self.focus, Focus::Sidebar | Focus::Panel);
        if is_outside {
            self.set_focus(self.last_region());
        }
        is_outside
    }

    /// Gives the focus to the next Pane of the open Tab, around its end.
    pub(super) fn next_pane(&mut self) {
        if self.thread.is_none() || self.back_into_tab() {
            return;
        }
        let view = self.view();
        let conversation = view.tab_id().is_none().then_some(Pane::Conversation);
        let terminals = view.terminals_of_tab().into_iter().cloned();
        let terminals = terminals.map(Pane::Terminal);
        let panes: Vec<Pane> = conversation.into_iter().chain(terminals).collect();
        let focused = view.focused_pane();
        let at = panes.iter().position(|pane| *pane == focused);
        let next = at.and_then(|at| panes.get((at + 1) % panes.len()));
        if let Some(next) = next.filter(|next| **next != focused).cloned() {
            self.focus_pane_here(next);
        }
    }

    /// Gives the focus back to the Pane of the open Tab that had it before, if it is still there.
    pub(super) fn last_pane(&mut self) {
        if self.thread.is_none() || self.back_into_tab() {
            return;
        }
        let view = self.view();
        let last = view.thread_panes().and_then(|panes| match view.tab_id() {
            None => panes.conversation.last.clone(),
            Some(id) => panes.tabs.get(id)?.last.clone(),
        });
        let is_there = last.as_ref().is_some_and(|pane| match pane {
            Pane::Conversation => view.tab_id().is_none(),
            Pane::Terminal(id) => view.terminals_of_tab().contains(&id),
            Pane::Placeholder => false,
        });
        if let Some(last) = last.filter(|_| is_there) {
            self.focus_pane_here(last);
        }
    }

    /// The Terminal of the focused Pane, for an action that arranges it. Without one, it says why
    /// with `else_say`, or that the Tab is of an unknown kind.
    fn pane_to_arrange(&mut self, else_say: &str) -> Option<TerminalId> {
        self.thread.as_ref()?;
        let why_not = match self.view().focused_pane() {
            Pane::Terminal(id) => return Some(id),
            Pane::Conversation => else_say,
            Pane::Placeholder => NEEDS_NEWER,
        };
        self.inform(why_not.to_owned());
        None
    }

    /// Has the focused Pane change places with the one next to it in this direction. The focus
    /// stays with its Terminal.
    pub(super) fn swap_pane(&mut self, towards: Direction) -> Option<Effect> {
        const FIXED: &str = "The conversation can't be swapped";
        let pane = self.pane_to_arrange(FIXED)?;
        let view = self.view();
        let geometry = render::tab_geometry(&view, self.size)?;
        let from = Pane::Terminal(pane.clone());
        match geometry.adjacent(view.tab_id(), &from, towards)? {
            Pane::Terminal(with) => self.edit_layout(LayoutOp::SwapPanes { pane, with }),
            Pane::Conversation | Pane::Placeholder => {
                self.inform(FIXED.to_owned());
                None
            }
        }
    }

    /// Moves the focused Pane to a terminal Tab of its own, which opens.
    pub(super) fn move_pane_to_new_tab(&mut self) -> Vec<Effect> {
        let Some(pane) = self.pane_to_arrange("The conversation can't move to a Tab") else {
            return Vec::new();
        };
        let view = self.view();
        if view.tab_id().is_some() && view.terminals_of_tab().len() < 2 {
            self.inform("The Pane already has a Tab of its own".to_owned());
            return Vec::new();
        }
        let (Some(layout), Some(thread_id)) = (view.layout(), view.open_thread()) else {
            return Vec::new();
        };
        let tab = unused_tab_id(layout, &pane);
        let thread_id = thread_id.clone();
        let move_pane = LayoutOp::MovePaneToNewTab {
            pane: pane.clone(),
            tab: tab.clone(),
        };
        let was_zoomed = view.is_zoomed();
        let mut effects: Vec<Effect> = self.edit_layout(move_pane).into_iter().collect();
        let layout = self.layouts.get(&self.index, &thread_id);
        if layout.is_some_and(|layout| find(layout, &tab).is_some()) {
            // It covers its new Tab anyway, and would cover what is split off there later.
            if was_zoomed {
                self.in_place(|app| {
                    effects.push(app.remember(Memory::Zoomed {
                        thread_id,
                        pane: None,
                    }));
                });
            }
            self.focus_pane(Some(tab), Pane::Terminal(pane));
        }
        effects
    }

    /// Asks for a new name for the open terminal Tab.
    pub(super) fn ask_tab_name(&mut self) {
        let view = self.view();
        let Some(layout) = view.layout() else {
            return;
        };
        let Some(tab) = view.tab_id().and_then(|id| find(layout, id)) else {
            return self.inform("The conversation Tab can't be renamed".to_owned());
        };
        let TabKind::Terminal { name, .. } = &tab.kind else {
            return;
        };
        let popup = Popup::RenameTab {
            tab: tab.id.clone(),
            name: name.clone().unwrap_or_default(),
        };
        self.open_popup(popup);
    }

    /// Closes the open terminal Tab and its Terminals, after a question if a program would end
    /// with them.
    pub(super) fn close_tab(&mut self) -> Vec<Effect> {
        if self.thread.is_none() {
            return Vec::new();
        }
        let Some(tab) = self.tab.id.clone() else {
            self.inform("The conversation Tab can't be closed".to_owned());
            return Vec::new();
        };
        let view = self.view();
        let runs = !view.running_in(&tab).is_empty();
        if runs && self.loaded.config.confirm_destructive {
            self.open_popup(Popup::CloseTab(tab));
            return Vec::new();
        }
        self.close_terminals_of(&tab)
    }

    /// Closes every Terminal of a Tab, which takes it out of the layout.
    pub(super) fn close_terminals_of(&self, tab: &TabId) -> Vec<Effect> {
        let terminals = self.view().terminals_in_tab(tab).into_iter().cloned();
        terminals.filter_map(|id| self.close_terminal(id)).collect()
    }

    /// Moves the open Tab one place.
    pub(super) fn move_tab(&mut self, direction: MoveDirection) -> Option<Effect> {
        self.thread.as_ref()?;
        let Some(tab) = self.tab.id.clone() else {
            self.inform("The conversation is always the first Tab".to_owned());
            return None;
        };
        self.edit_layout(LayoutOp::MoveTab { tab, direction })
    }

    /// Has the focused Pane cover its Tab, or no longer.
    pub(super) fn toggle_zoom(&mut self) -> Option<Effect> {
        let thread_id = self.thread.as_ref()?.id.clone();
        let view = self.view();
        let pane = if view.is_zoomed() {
            None
        } else {
            // The conversation comes on top of its Tab's Terminal.
            let others = usize::from(view.tab_id().is_none());
            // One that is alone covers it anyway.
            if view.terminals_of_tab().len() + others < 2 {
                return None;
            }
            Some(view.focused_pane())
        };
        let mut effect = None;
        self.in_place(|app| effect = Some(app.remember(Memory::Zoomed { thread_id, pane })));
        effect
    }

    /// Opens a terminal Tab after the open one, with a shell where the Thread runs.
    pub(super) fn new_tab(&mut self) -> Option<Effect> {
        let position = match self.tab.id.clone() {
            None => NewTabPosition::AfterConversation,
            Some(tab_id) => NewTabPosition::After { tab_id },
        };
        self.open_terminal(TerminalOpenPlacement::NewTab { position }, None)
    }

    /// Splits the focused Pane of the open terminal Tab. The new shell starts where its Terminal is
    /// now.
    pub(super) fn split_pane(&mut self, direction: SplitDirection) -> Option<Effect> {
        let Some(terminal_id) = self.focused_in_tab().cloned() else {
            self.inform(NEEDS_NEWER.to_owned());
            return None;
        };
        let record = self.index.terminal(&terminal_id);
        let cwd = record.map(|record| record.cwd.clone());
        let cwd = cwd.filter(|cwd| !cwd.is_empty());
        let split = TerminalOpenPlacement::Split {
            terminal_id,
            direction,
        };
        self.open_terminal(split, cwd)
    }

    /// Opens a shell in the open Thread, whose Pane then gets the focus.
    fn open_terminal(
        &mut self,
        placement: TerminalOpenPlacement,
        cwd: Option<String>,
    ) -> Option<Effect> {
        self.open_in_thread(TerminalOpen {
            cwd,
            placement: Some(placement),
            ..TerminalOpen::default()
        })
    }

    /// Opens this Terminal in the open Thread. Its Pane then gets the focus.
    pub(super) fn open_in_thread(&mut self, open: TerminalOpen) -> Option<Effect> {
        let Some(thread) = &self.thread else {
            self.inform("There is no Thread here for a Terminal".to_owned());
            return None;
        };
        let open = RequestBody::TerminalOpen(Box::new(TerminalOpen {
            thread_id: Some(thread.id.clone()),
            ..open
        }));
        self.awaited_pane = Some(AwaitedPane::Opening(open.clone()));
        self.ask_once(open)
    }

    /// Takes Steady's answer to a request that opens a Terminal in a Tab.
    pub(super) fn terminal_opened(
        &mut self,
        mut open: Box<TerminalOpen>,
        outcome: Outcome,
    ) -> Option<Effect> {
        let is_awaited = match &self.awaited_pane {
            Some(AwaitedPane::Opening(RequestBody::TerminalOpen(awaited))) => *awaited == open,
            _ => false,
        };
        match outcome {
            Outcome::Result(ResponseBody::TerminalOpened { terminal_id }) if is_awaited => {
                self.awaited_pane = Some(AwaitedPane::Opened(terminal_id));
                self.go_to_opened();
            }
            Outcome::Result(_) => {}
            // The directory of the Terminal beside it has gone, or is on a machine that its shell
            // went on to. The Thread's own does instead.
            Outcome::Error(error) if error.code == ErrorCode::InvalidCwd && open.cwd.is_some() => {
                open.cwd = None;
                let again = RequestBody::TerminalOpen(open);
                if is_awaited {
                    self.awaited_pane = Some(AwaitedPane::Opening(again.clone()));
                }
                return self.ask_once(again);
            }
            Outcome::Error(error) => {
                if is_awaited {
                    self.awaited_pane = None;
                }
                self.fail(why_not_opened(error));
            }
        }
        None
    }

    /// Goes to the Pane of the Terminal that Steady has opened for the user, once the layout has it.
    pub(super) fn go_to_opened(&mut self) {
        let Some(AwaitedPane::Opened(terminal)) = &self.awaited_pane else {
            return;
        };
        let terminal = terminal.clone();
        let layout = self.view().layout();
        let pane = layout.and_then(|layout| layout.conversation_pane.as_ref());
        if pane.is_some_and(|pane| pane.visible && pane.terminal == terminal) {
            self.focus_pane(None, Pane::Terminal(terminal));
            return;
        }
        let mut tabs = layout.into_iter().flat_map(|layout| &layout.tabs);
        let tab = tabs.find(|tab| terminals_in(tab).contains(&&terminal));
        if let Some(id) = tab.map(|tab| tab.id.clone()) {
            self.focus_pane(Some(id), Pane::Terminal(terminal));
        }
    }

    /// Closes the focused Pane, after a question if a program would end with it. On the
    /// conversation Tab without a focused Terminal Pane, opens the Archive/Delete close dialog
    /// (for the selected sidebar Thread when the sidebar has focus, else the open Thread).
    pub(super) fn close_pane(&mut self) -> Vec<Effect> {
        let Some(thread_id) = self.thread.as_ref().map(|thread| thread.id.clone()) else {
            return Vec::new();
        };
        let view = self.view();
        if view.is_on_unknown_tab() {
            self.inform(NEEDS_NEWER.to_owned());
            return Vec::new();
        }
        let is_on_conversation_tab = view.tab_id().is_none();
        let Some(terminal) = self.focused_terminal().cloned() else {
            if is_on_conversation_tab {
                if self.focus == Focus::Sidebar {
                    return self.open_close_thread_dialog();
                }
                if matches!(
                    self.focus,
                    Focus::Conversation | Focus::Composer | Focus::Pending
                ) {
                    return self.open_close_thread_dialog_for(thread_id);
                }
            }
            // The sidebar may even cover the Pane.
            self.inform("No Pane has the focus".to_owned());
            return Vec::new();
        };
        let record = self.index.terminal(&terminal);
        let runs = record.is_some_and(|record| record.is_running_program());
        if runs && self.loaded.config.confirm_destructive {
            self.open_popup(Popup::ClosePane(terminal));
            return Vec::new();
        }
        self.close_terminal(terminal).into_iter().collect()
    }

    /// Closes a Terminal, which takes its Pane out of the layout.
    pub(super) fn close_terminal(&self, terminal_id: TerminalId) -> Option<Effect> {
        self.ask_once(RequestBody::TerminalClose { terminal_id })
    }

    /// Asks Steady for this, unless it was asked already and hasn't answered.
    pub(super) fn ask_once(&self, request: RequestBody) -> Option<Effect> {
        let is_asked = self.unanswered.values().any(|body| *body == request);
        (!is_asked).then_some(Effect::Request(request))
    }

    /// Leaves the Tab, the Pane and the zoom that the layout no longer has.
    pub(super) fn follow_layout(&mut self) -> Option<Effect> {
        let Some(thread) = &self.thread else {
            if matches!(
                self.popup,
                Some(Popup::ClosePane(_) | Popup::RenameTab { .. } | Popup::CloseTab(_))
            ) {
                self.close_popup();
            }
            return None;
        };
        let thread_id = thread.id.clone();
        let layout = self.layouts.get(&self.index, &thread_id);
        let tabs = layout.into_iter().flat_map(|layout| &layout.tabs);
        let tabs: Vec<TabId> = tabs.map(|tab| tab.id.clone()).collect();
        let terminals = layout.map(|layout| layout.terminals());
        let has = |id: &TerminalId| terminals.as_ref().is_some_and(|all| all.contains(&id));

        let is_asked_of_gone = match &self.popup {
            Some(Popup::ClosePane(id)) => !has(id),
            Some(Popup::RenameTab { tab, .. } | Popup::CloseTab(tab)) => !tabs.contains(tab),
            _ => false,
        };
        let panes = self.state.thread_panes.get(&thread_id);
        let zoomed = panes.and_then(|panes| panes.zoomed.as_ref());
        // Without a layout, it isn't known. The conversation covers nothing once it is alone.
        let is_zoom_gone = layout.is_some_and(|layout| match zoomed {
            Some(Pane::Terminal(id)) => !has(id),
            Some(Pane::Conversation) => layout.conversation_pane.is_none(),
            Some(Pane::Placeholder) | None => false,
        });
        let has_pane = self
            .layouts
            .conversation_pane(&self.index, &thread_id)
            .is_some();

        let before = std::mem::replace(&mut self.tabs, tabs);
        if is_asked_of_gone {
            self.close_popup();
        }
        match &self.tab.id {
            Some(id) if !self.tabs.contains(id) => {
                // The one that was at its left, or else the conversation.
                let left = before.iter().take_while(|it| *it != id);
                let next = left.filter(|it| self.tabs.contains(it)).last().cloned();
                if matches!(self.focus, Focus::Terminal | Focus::Placeholder) {
                    self.open_tab(next);
                } else {
                    self.tab = OpenTab {
                        id: next,
                        pane: None,
                    };
                }
            }
            None if self.focus == Focus::Terminal && !has_pane => {
                self.set_focus(self.main_region());
            }
            _ => {}
        }
        is_zoom_gone.then(|| {
            self.remember(Memory::Zoomed {
                thread_id,
                pane: None,
            })
        })
    }
}

/// An id that no Tab of this layout has, for the one that this Terminal's Pane moves to.
fn unused_tab_id(layout: &ThreadLayout, terminal: &TerminalId) -> TabId {
    let first = format!("tab_{}", terminal.as_str());
    let numbered = (2..).map(|number| format!("{first}_{number}"));
    let mut ids = std::iter::once(first.clone())
        .chain(numbered)
        .map(TabId::new);
    let unused = ids.find(|id| find(layout, id).is_none());
    unused.expect("there are more ids than Tabs")
}

/// Why Steady didn't open a Terminal.
pub(super) fn why_not_opened(error: RequestError) -> String {
    match error.code {
        ErrorCode::UnknownProject => "Only a Thread in a Project has Terminals".to_owned(),
        _ => error.message,
    }
}
