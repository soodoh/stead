//! The Terminals on the screen: each has a View attached, with a mirror to draw it from.
//!
//! What shows follows from the state, as [`render::terminals`] lays it out. After each input the
//! app attaches a View to every Terminal that shows now, detaches the ones that no longer do, and
//! tells Steady their sizes. A Terminal that doesn't show is only known by its record in the
//! Environment index, which is also where its Tab's marks come from.
//!
//! One Terminal can be shown over the whole screen, which then has every key but `stead`'s own.
//! It covers the rest until its program ends or the user stops it.

use std::collections::BTreeMap;
use std::time::Duration;

use ratatui::crossterm::event::KeyEvent;
use stead_protocol::layout::TabId;
use stead_protocol::request::{ErrorCode, RequestBody, RequestError};
use stead_protocol::stream::SubscriptionId;
use stead_protocol::terminal::{TerminalEndReason, TerminalId, TerminalPalette, TerminalSize};

use super::index::{Index, TerminalRecord, TerminalState};
use super::tabs::{find, terminals_in};
use super::{App, ConnectionState, CopySource, Effect, Exit, Focus, Topic, ViewState};
use crate::config::Osc52;
use crate::keymap::{Action, Context};
use crate::render;
use crate::render::terminal::Mirror;
use crate::terminal_input;

/// The Terminal that shows over the whole screen.
#[derive(Debug)]
pub(crate) struct FullScreen {
    pub(crate) terminal: TerminalId,
    /// What its header calls it.
    pub(crate) title: String,
    /// Whether the index has had its record, which it may not have yet when it opens. Only then
    /// does a missing record say that it has ended.
    is_listed: bool,
}

/// What a Tab has to say about a Terminal of its that doesn't show.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Mark {
    /// It has new output.
    Activity,
    /// It has rung the bell, which it may have done along with other output.
    Bell,
}

/// What shows of a Terminal.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PaneState<'a> {
    /// Its snapshot is on its way.
    Attaching,
    Running(&'a Mirror),
    /// Its program has ended, for this reason if it is known. Its last screen may be gone.
    Ended {
        reason: Option<&'a TerminalEndReason>,
        mirror: Option<&'a Mirror>,
    },
    /// No View can be attached, for the reason that Steady gave, if it gave one.
    NotAttachable(Option<&'a str>),
}

/// The Views attached to Terminals, and what the others have done meanwhile.
#[derive(Debug, Default)]
pub(crate) struct Terminals {
    views: BTreeMap<TerminalId, AttachedView>,
    seen: BTreeMap<TerminalId, Seen>,
    /// The one whose program was last told that it has the focus, if it wants to know, and not yet
    /// that it has lost it.
    told_focus: Option<TerminalId>,
}

/// A View of a Terminal that shows.
#[derive(Debug)]
struct AttachedView {
    attachment: Attachment,
    /// There is none until the snapshot has arrived.
    mirror: Option<Mirror>,
    /// Whether the mirror is of a program that has ended. After a Restart it still is, until the
    /// new program's snapshot arrives.
    is_of_ended: bool,
}

#[derive(Debug)]
enum Attachment {
    /// It is about to be asked for.
    Due,
    /// Its subscription id was reused after a queued `SubscribeFailed` that has not arrived yet.
    AwaitingRefusal(u64),
    Subscribed(SubscriptionId, TerminalSize),
    /// Steady refused, and said why.
    Refused(String),
}

/// What a Terminal has done, and whether that was seen.
#[derive(Debug)]
struct Seen {
    bells: Count,
    /// In bytes.
    output: Count,
    mark: Option<Mark>,
}

/// How often a Terminal has done something.
///
/// Its record says that a while after it happened: up to 10 seconds, for output. So what a View has
/// received is counted too, or it would be taken for new once the Terminal no longer shows. What
/// was in the View's snapshot can't be, so that much may still be.
#[derive(Debug)]
struct Count {
    /// What the record said last.
    recorded: u64,
    /// The least that it has come to.
    seen: u64,
}

impl Terminals {
    /// Takes over what the index says now. What a Terminal did before it was first heard of doesn't
    /// count as new.
    fn index_changed(&mut self, index: &Index) {
        self.seen.retain(|id, _| index.terminal(id).is_some());
        for (id, record) in index.terminals() {
            match self.seen.get_mut(id) {
                Some(seen) => seen.note(record),
                None => {
                    self.seen.insert(id.clone(), Seen::new(record));
                }
            }
        }
    }

    /// Has the Terminal attached again, if Steady refused that: its record has changed.
    fn try_again(&mut self, id: &TerminalId) {
        self.views.retain(|it, view| it != id || !view.can_retry());
    }

    /// The ids of every Terminal View currently shown and tracked on this connection.
    pub(super) fn shown_ids(&self) -> impl Iterator<Item = &TerminalId> {
        self.views.keys()
    }

    fn by_subscription(&mut self, id: SubscriptionId) -> Option<(&TerminalId, &mut AttachedView)> {
        self.views
            .iter_mut()
            .find(|(_, view)| view.subscription() == Some(id))
    }
}

impl AttachedView {
    fn subscription(&self) -> Option<SubscriptionId> {
        match self.attachment {
            Attachment::Subscribed(id, _) => Some(id),
            Attachment::Due | Attachment::AwaitingRefusal(_) | Attachment::Refused(_) => None,
        }
    }

    fn can_retry(&self) -> bool {
        matches!(
            self.attachment,
            Attachment::Refused(_) | Attachment::AwaitingRefusal(_)
        )
    }
}

impl Seen {
    fn new(record: &TerminalRecord) -> Self {
        Self {
            bells: Count::new(record.bell_count),
            output: Count::new(record.output_count),
            mark: None,
        }
    }

    /// Takes over what its record says now, and marks what is new.
    fn note(&mut self, record: &TerminalRecord) {
        let wrote = self.output.record(record.output_count);
        let rang = self.bells.record(record.bell_count);
        let marks = [wrote.then_some(Mark::Activity), rang.then_some(Mark::Bell)];
        self.mark = marks.into_iter().fold(self.mark, Option::max);
    }
}

impl Count {
    fn new(recorded: u64) -> Self {
        Self {
            recorded,
            seen: recorded,
        }
    }

    /// Takes over what the record says now, and returns whether that is more than was seen.
    fn record(&mut self, now: u64) -> bool {
        if now < self.recorded {
            // A Restart, which starts it from 0 again.
            self.seen = 0;
        }
        self.recorded = now;
        let is_new = now > self.seen;
        self.seen = self.seen.max(now);
        is_new
    }

    /// Counts what a View has received.
    fn receive(&mut self, more: usize) {
        self.seen = self.seen.saturating_add(more as u64);
    }
}

impl<'a> ViewState<'a> {
    /// What shows of a Terminal.
    pub(crate) fn pane_state(&self, id: &TerminalId) -> PaneState<'a> {
        let view = self.terminals.views.get(id);
        let mirror = view.and_then(|view| view.mirror.as_ref());
        let record = self.index.terminal(id);
        if let Some(TerminalState::Ended(reason)) = record.map(|record| &record.state) {
            let reason = reason.as_ref();
            return PaneState::Ended { reason, mirror };
        }
        if record.is_some_and(|record| !record.attachable) {
            return PaneState::NotAttachable(None);
        }
        match (view.map(|view| &view.attachment), mirror) {
            (Some(Attachment::Refused(why)), _) => PaneState::NotAttachable(Some(why)),
            (_, Some(mirror)) => PaneState::Running(mirror),
            (_, None) => PaneState::Attaching,
        }
    }

    /// What the conversation Tab, or else this one, has to say about its Terminals that don't show.
    pub(crate) fn tab_mark(&self, tab: Option<&TabId>) -> Option<Mark> {
        let layout = self.layout()?;
        let terminals: Vec<&TerminalId> = match tab {
            None => {
                let pane = layout.conversation_pane.iter();
                pane.map(|pane| &pane.terminal).collect()
            }
            Some(id) => terminals_in(find(layout, id)?),
        };
        let seen = terminals.iter().map(|id| self.terminals.seen.get(id));
        seen.filter_map(|seen| seen?.mark).max()
    }
}

impl App {
    /// What the open Thread's conversation Tab, or else this Tab of its, is marked with: something
    /// that one of its Terminals did since it last showed.
    pub fn tab_mark(&self, tab: Option<&TabId>) -> Option<Mark> {
        self.view().tab_mark(tab)
    }

    /// Shows this Terminal over the whole screen under this title, until its program ends or the
    /// user stops it. This is for a Terminal that isn't in any Thread's layout, such as the one
    /// that signs in to a Harness profile.
    pub fn open_full_screen_terminal(
        &mut self,
        terminal: TerminalId,
        title: String,
    ) -> Vec<Effect> {
        // Those are for what had the focus until now.
        let held = self.type_held_keys();
        // What was under way behind it would take its keys.
        self.close_popup();
        self.close_find();
        self.page_state.is_searching = false;
        self.copying = None;
        self.resizing = false;
        self.notice = None;
        self.full_screen = Some(FullScreen {
            terminal,
            title,
            is_listed: false,
        });
        self.follow_full_screen();
        self.after_call(held.into_iter().collect())
    }

    /// Closes the full-screen View once the index says that its Terminal has ended.
    fn follow_full_screen(&mut self) {
        let Some(full) = &mut self.full_screen else {
            return;
        };
        let is_over = match self.index.terminal(&full.terminal) {
            Some(record) => {
                full.is_listed = true;
                matches!(record.state, TerminalState::Ended(_))
            }
            None => full.is_listed,
        };
        if is_over {
            self.close_full_screen();
        }
    }

    fn close_full_screen(&mut self) {
        if let Some(full) = self.full_screen.take() {
            self.full_screen_closed(&full.terminal);
        }
        // The keys pressed so far were for it.
        self.pending = Default::default();
    }

    /// Carries out an action while a Terminal shows over the whole screen.
    pub(super) fn full_screen_action(&mut self, action: Action) -> Vec<Effect> {
        match action {
            // The key that closes a Pane, which ends its program.
            Action::ClosePane => {
                let terminal = self.full_screen.as_ref().map(|it| it.terminal.clone());
                self.close_full_screen();
                let close = terminal.map(|terminal_id| RequestBody::TerminalClose { terminal_id });
                return close.map(Effect::Request).into_iter().collect();
            }
            Action::Quit => return vec![Effect::Exit(Exit::Quit)],
            Action::Help => self.toggle_help(),
            Action::CopyMode => self.start_copy_mode(),
            Action::QuickSelect => self.start_quick_select(),
            // The others act on what it covers.
            _ => {}
        }
        Vec::new()
    }

    /// Takes over what the index says of Terminals, of which this one has changed, or all may have.
    pub(super) fn terminals_changed(&mut self, id: Option<TerminalId>) {
        self.terminals.index_changed(&self.index);
        for (id, view) in &mut self.terminals.views {
            view.is_of_ended |= has_ended(&self.index, id);
        }
        if let Some(id) = id {
            self.terminals.try_again(&id);
        }
        self.follow_full_screen();
    }

    /// Attaches the Terminals that show now, and detaches those that no longer do.
    pub(super) fn sync_terminals(&mut self) -> Vec<Effect> {
        let mut effects: Vec<_> = self.follow_layout().into_iter().collect();
        effects.extend(self.follow_terminal_popup());
        let view = self.view();
        let mut shown = render::terminals(&view, self.size);
        let mut seen: Vec<TerminalId> = shown.iter().map(|(id, _)| id.clone()).collect();
        // A terminal Tab that shows is seen whole, though a Pane that covers it hides the others.
        let is_covered = view.full_screen.is_some() || view.terminal_popup.is_some();
        if !shown.is_empty() && !is_covered && view.tab_id().is_some() {
            seen = view.terminals_of_tab().into_iter().cloned().collect();
        }
        for id in &seen {
            if let Some(seen) = self.terminals.seen.get_mut(id) {
                seen.mark = None;
            }
        }
        // Steady would only refuse to attach those.
        shown.retain(|(id, _)| self.index.terminal(id).is_none_or(|it| it.attachable));
        // First, since a Pane that loses the focus may no longer show.
        effects.extend(self.tell_focus());
        let mut unsubscribed = Vec::new();
        self.terminals.views.retain(|id, view| {
            let is_shown = shown.iter().any(|(it, _)| it == id);
            // One that is due gets its subscription first, so that it can be ended.
            if is_shown || matches!(view.attachment, Attachment::Due) {
                return true;
            }
            unsubscribed.extend(view.subscription());
            false
        });
        for id in unsubscribed {
            effects.push(self.unsubscribe(id));
        }
        // Emit every resize before any new attach so a stale resize cannot hit a reused id.
        let mut subscribes = Vec::new();
        for (id, size) in shown {
            if let Some(view) = self.terminals.views.get_mut(&id) {
                if let Attachment::Subscribed(subscription_id, its_size) = &mut view.attachment
                    && *its_size != size
                {
                    *its_size = size;
                    effects.push(Effect::ResizeTerminal(*subscription_id, size));
                }
                continue;
            }
            let view = AttachedView {
                attachment: Attachment::Due,
                mirror: None,
                is_of_ended: false,
            };
            self.terminals.views.insert(id.clone(), view);
            subscribes.push(Effect::Subscribe(Topic::Terminal(id, size)));
        }
        effects.extend(subscribes);
        effects
    }

    /// Records the subscription of the View that was asked for.
    pub(super) fn attached(
        &mut self,
        terminal: &TerminalId,
        size: TerminalSize,
        id: SubscriptionId,
    ) {
        if let Some(view) = self.terminals.views.get_mut(terminal) {
            view.attachment = Attachment::Subscribed(id, size);
        }
    }

    /// Makes a View's mirror, or makes it anew, from the Terminal's snapshot.
    pub(super) fn mirror(&mut self, id: SubscriptionId, size: TerminalSize, snapshot: &[u8]) {
        let found = self.terminals.by_subscription(id);
        let Some(terminal) = found.map(|(terminal, _)| terminal.clone()) else {
            return;
        };
        let height = self.screen_height(&terminal);
        if let Some((terminal, view)) = self.terminals.by_subscription(id) {
            // The same program's screen stays scrolled back as far as it was.
            let before = view.mirror.as_ref().filter(|_| !view.is_of_ended);
            let scrolled = before.map_or(0, Mirror::scrolled);
            view.is_of_ended = has_ended(&self.index, terminal);
            match Mirror::new(size, snapshot).and_then(|mut mirror| {
                if scrolled > 0 {
                    let back = isize::try_from(scrolled).unwrap_or(isize::MAX);
                    mirror.scroll(-back, height)?;
                }
                Ok(mirror)
            }) {
                Ok(mirror) => view.mirror = Some(mirror),
                Err(error) => {
                    view.mirror = None;
                    self.fail(error.to_string());
                }
            }
        }
    }

    /// Feeds a mirror, and hands on what the program wrote to the clipboard.
    pub(super) fn terminal_output(&mut self, id: SubscriptionId, output: &[u8]) -> Vec<Effect> {
        let Some((terminal, view)) = self.terminals.by_subscription(id) else {
            return Vec::new();
        };
        let Some(mirror) = &mut view.mirror else {
            return Vec::new();
        };
        let fed = mirror.feed(output);
        let terminal = terminal.clone();
        if let Some(seen) = self.terminals.seen.get_mut(&terminal) {
            seen.output.receive(output.len());
            seen.bells.receive(fed.bells);
        }
        match self.loaded.config.terminal.osc52 {
            Osc52::Write => {
                let copies = fed.copies.into_iter();
                copies.map(Effect::CopyForProgram).collect()
            }
            Osc52::Off => Vec::new(),
        }
    }

    /// Detaches the View holding `id` so its id can go to a new subscription while waiting for
    /// its queued `SubscribeFailed`.
    pub(super) fn retire_terminal_subscription(
        &mut self,
        id: SubscriptionId,
    ) -> Option<(TerminalId, u64)> {
        let terminal = self.terminals.by_subscription(id)?.0.clone();
        let token = self.next_retirement();
        let view = self.terminals.views.get_mut(&terminal)?;
        view.attachment = Attachment::AwaitingRefusal(token);
        view.mirror = None;
        Some((terminal, token))
    }

    /// Takes Steady's refusal to attach a View, if it is about one.
    pub(super) fn attach_refused(&mut self, id: SubscriptionId, error: &RequestError) -> bool {
        let Some((terminal, _)) = self.terminals.by_subscription(id) else {
            return false;
        };
        let terminal = terminal.clone();
        self.mark_refused(&terminal, error);
        true
    }

    /// Applies a queued `SubscribeFailed` to a View retired when its subscription id was reused,
    /// if that View is still awaiting the refusal for `token`.
    pub(super) fn refuse_retired_terminal(
        &mut self,
        terminal: &TerminalId,
        token: u64,
        error: &RequestError,
    ) {
        let awaiting = self.terminals.views.get(terminal).is_some_and(
            |view| matches!(view.attachment, Attachment::AwaitingRefusal(it) if it == token),
        );
        if awaiting {
            self.mark_refused(terminal, error);
        }
    }

    fn mark_refused(&mut self, terminal: &TerminalId, error: &RequestError) {
        if let Some(view) = self.terminals.views.get_mut(terminal) {
            view.attachment = Attachment::Refused(error.message.clone());
            view.mirror = None;
        }
        // It ended before the index could tell of it.
        if error.code == ErrorCode::UnknownTerminal {
            let full = self.full_screen.as_ref();
            let popup = self.terminal_popup.as_ref();
            if full.is_some_and(|full| full.terminal == *terminal) {
                self.close_full_screen();
            } else if popup.and_then(|popup| popup.terminal()) == Some(terminal) {
                self.forget_terminal_popup();
            }
        }
    }

    /// Has what was refused tried again: another Steady may answer now.
    pub(super) fn forget_refusals(&mut self) {
        self.terminals.views.retain(|_, view| !view.can_retry());
    }

    /// The Terminal that keys go to: the one over the whole screen, or else the popup's, or else
    /// the one in the Pane that has the focus, if one has.
    pub(super) fn focused_terminal(&self) -> Option<&TerminalId> {
        if let Some(full) = &self.full_screen {
            return Some(&full.terminal);
        }
        // Until it has one, keys go nowhere.
        if let Some(popup) = &self.terminal_popup {
            return popup.terminal();
        }
        // `view` asks for this, so it can't be asked.
        let thread = self.thread.as_ref();
        let thread = thread.filter(|_| self.focus == Focus::Terminal)?;
        match self.tab_id() {
            None => self.layouts.conversation_pane(&self.index, &thread.id),
            Some(_) => self.focused_in_tab(),
        }
    }

    /// Whether the focused Terminal's program has ended.
    pub(super) fn is_on_ended_terminal(&self) -> bool {
        let focused = self.focused_terminal();
        focused.is_some_and(|id| has_ended(&self.index, id))
    }

    /// How many rows the screen of a Terminal has where it shows.
    fn screen_height(&self, id: &TerminalId) -> u16 {
        let on = CopySource::Terminal(id.clone());
        render::area_of(&self.view(), self.size, &on).height
    }

    /// Whether what shows of a Terminal is that its program has ended.
    pub(super) fn shows_as_ended(&self, id: &TerminalId) -> bool {
        matches!(self.view().pane_state(id), PaneState::Ended { .. })
    }

    /// The mirror of a Terminal whose View is attached.
    pub(super) fn mirror_of(&self, id: &TerminalId) -> Option<&Mirror> {
        self.terminals.views.get(id)?.mirror.as_ref()
    }

    /// Scrolls what shows of a Terminal back by a negative number of lines, or on towards its
    /// screen.
    pub(super) fn scroll_terminal(&mut self, id: &TerminalId, lines: isize) {
        let height = self.screen_height(id);
        let view = self.terminals.views.get_mut(id);
        let Some(mirror) = view.and_then(|view| view.mirror.as_mut()) else {
            return;
        };
        if let Err(error) = mirror.scroll(lines, height) {
            self.fail(error.to_string());
        }
    }

    /// Sends a Terminal's program what `encode` makes of its mirror, if that is anything. Until its
    /// View is attached, there are no modes to encode for, and nothing is sent.
    pub(super) fn send_input(
        &mut self,
        id: &TerminalId,
        encode: impl FnOnce(&mut Mirror) -> Result<Vec<u8>, stead_vt::Error>,
    ) -> Option<Effect> {
        if has_ended(&self.index, id) {
            return None;
        }
        let view = self.terminals.views.get_mut(id)?;
        let subscription = view.subscription()?;
        match encode(view.mirror.as_mut()?) {
            Ok(bytes) => (!bytes.is_empty()).then_some(Effect::TerminalInput(subscription, bytes)),
            Err(error) => {
                self.fail(error.to_string());
                None
            }
        }
    }

    /// Types keys into the focused Terminal.
    pub(super) fn type_keys(&mut self, keys: &[KeyEvent]) -> Option<Effect> {
        let id = self.focused_terminal()?.clone();
        self.send_input(&id, |mirror| {
            let mut bytes = Vec::new();
            for key in keys {
                bytes.extend(terminal_input::key(mirror, *key)?);
            }
            Ok(bytes)
        })
    }

    /// Lets time pass for the keys that are held back from the focused Terminal, since they may
    /// start a sequence such as `C-\ C-n`, and types them once it was too long.
    pub(super) fn hold_keys(&mut self, passed: Duration) -> Option<Effect> {
        if self.context() != Context::Terminal {
            return None;
        }
        let keys = self.pending.wait(passed);
        self.type_keys(&keys)
    }

    /// Types the keys that are held back from the focused Terminal, before something else happens.
    pub(super) fn type_held_keys(&mut self) -> Option<Effect> {
        if self.context() != Context::Terminal {
            return None;
        }
        let keys = self.pending.give_up();
        self.type_keys(&keys)
    }

    /// Pastes into the focused Terminal, after the keys that were held back from it.
    pub(super) fn paste_in_terminal(&mut self, text: &str) -> Vec<Effect> {
        let Some(id) = self.focused_terminal().cloned() else {
            return Vec::new();
        };
        let held = self.type_held_keys();
        let pasted = self.send_input(&id, |mirror| terminal_input::paste(mirror, text));
        held.into_iter().chain(pasted).collect()
    }

    /// Tells the programs that ask for it which one has the focus, if that has changed. None has it
    /// while another window does.
    fn tell_focus(&mut self) -> Vec<Effect> {
        // It wouldn't arrive.
        if self.connection != ConnectionState::Connected {
            return Vec::new();
        }
        let can_be_told = |id: &&TerminalId| {
            let view = self.terminals.views.get(*id);
            view.is_some_and(|view| view.mirror.is_some() && !view.is_of_ended)
        };
        let focused = self
            .focused_terminal()
            .filter(|_| self.focus_tracker.is_focused());
        let focused = focused.filter(can_be_told).cloned();
        if focused == self.terminals.told_focus {
            return Vec::new();
        }
        let before = std::mem::replace(&mut self.terminals.told_focus, focused.clone());
        let changes = [(before, false), (focused, true)];
        let told = changes.into_iter().filter_map(|(id, gained)| {
            self.send_input(&id?, |mirror| terminal_input::focus(mirror, gained))
        });
        told.collect()
    }

    /// Restarts the focused Terminal, or closes it, once its program has ended.
    pub(super) fn ask_of_terminal(
        &self,
        request: impl FnOnce(TerminalId) -> RequestBody,
    ) -> Option<Effect> {
        if !self.is_on_ended_terminal() {
            return None;
        }
        self.ask_once(request(self.focused_terminal()?.clone()))
    }

    /// Takes the outer terminal's colours, for Steady to answer programs with.
    pub(super) fn palette(&mut self, palette: TerminalPalette) -> Option<Effect> {
        self.palette = Some(palette);
        self.send_palette()
    }

    /// Tells Steady the outer terminal's colours, which it forgets with the connection.
    pub(super) fn send_palette(&self) -> Option<Effect> {
        let palette = self.palette.clone()?;
        (self.connection == ConnectionState::Connected)
            .then_some(Effect::Request(RequestBody::TerminalPalette { palette }))
    }
}

/// Whether the index says that a Terminal's program has ended.
fn has_ended(index: &Index, id: &TerminalId) -> bool {
    let record = index.terminal(id);
    record.is_some_and(|record| matches!(record.state, TerminalState::Ended(_)))
}
