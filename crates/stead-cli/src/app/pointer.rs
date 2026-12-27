//! What the mouse does. [`render::hit`] says what is under it, from the same layout that drew it.

use std::time::Duration;

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Position;
use stead_protocol::Timestamp;
use stead_protocol::terminal::TerminalId;
use stead_protocol::thread_log::ThreadId;
use stead_vt::MouseTracking;

use super::outline::Move;
use super::popup::{Choice, PickerKind};
use super::sidebar::Entry;
use super::{App, CopySource, Effect, Focus, PaneState, Toggle};
use crate::config::View;
use crate::copy_mode::{Outcome, Position as LinePosition, Unit};
use crate::geometry::{Border, Pane};
use crate::render;
use crate::render::folding::BlockId;
use crate::terminal_input;

/// How many lines one step of the mouse wheel scrolls.
pub(super) const WHEEL_LINES: usize = 3;

/// Something on the screen that a click acts on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Hit {
    /// The button that shows or hides the sidebar.
    SidebarButton,
    /// The Project's name, in the sidebar or the bottom bar.
    ProjectPill,
    /// An entry of the sidebar.
    Sidebar(Entry),
    /// One of the header's toggles.
    Toggle(Toggle),
    /// The bottom bar's count of what needs the user.
    NeedsYou,
    /// The bottom bar's help key.
    Help,
    /// The note about the Option key.
    Tip,
    Conversation,
    /// A block of the conversation, which doesn't open or fold there.
    Block(BlockId),
    /// A row of the conversation that opens this block, or folds it.
    OpenOrFold(BlockId),
    /// The button of a proposed plan that has the agent carry it out.
    ImplementPlan,
    /// The line about what a Turn changed.
    TurnDiff,
    /// A link in the conversation to this Thread.
    Thread(ThreadId),
    Composer,
    /// A Pane of the open Tab, other than the conversation.
    Pane(Pane),
    /// A border between Panes that can be dragged, which is part of this one.
    Border(Border, Pane),
    /// A part of the outline page.
    Page(super::outline::Part),
    /// The line that closes a page's sheet.
    CloseSheet,
    /// A row of the open picker.
    Choice(Choice),
    /// The option at this place in the filters popup.
    FilterOption(usize),
    /// The open popup, but none of its rows.
    Popup,
    /// Anywhere else while a popup is open.
    OutsidePopup,
}

/// How soon after a press another one at the same place makes it a double or a triple click.
const CLICK_TIME: Duration = Duration::from_millis(500);

/// How many lines around those that show a drag can reach in a Terminal, by scrolling while it
/// goes on.
const DRAG_REACH: u32 = 1000;

/// A press of the left button on what can be selected, which lasts until the button is up.
#[derive(Debug)]
pub(super) struct Selecting {
    on: CopySource,
    /// Where it was pressed.
    at: Position,
    unit: Unit,
    /// Whether the press opened or folded a block, which a drag takes back.
    has_toggled: bool,
    /// Once something is selected, whether the mouse started copy mode for that.
    started: Option<bool>,
}

/// The last press on what can be selected.
#[derive(Debug)]
pub(super) struct Click {
    at: Position,
    time: Option<Timestamp>,
    unit: Unit,
}

/// The buttons of the mouse whose presses went to the program in this Terminal, which gets their
/// moves and releases too.
#[derive(Debug)]
pub(super) struct ProgramPress {
    terminal: TerminalId,
    buttons: Vec<MouseButton>,
}

impl App {
    pub(super) fn mouse(&mut self, mouse: MouseEvent) -> Vec<Effect> {
        let at = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::ScrollUp => return self.wheel(mouse, true),
            MouseEventKind::ScrollDown => return self.wheel(mouse, false),
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => {
                return self.send_if_wanted(mouse);
            }
            MouseEventKind::Down(button) => return self.press(mouse, button),
            MouseEventKind::Drag(button) => {
                if let Some(terminal) = self.pressed_in_program(button) {
                    return self.send_mouse(&terminal, mouse);
                }
                if button == MouseButton::Left {
                    if self.selecting.is_some() {
                        self.drag_selection(at);
                    } else {
                        return self.drag_border(at).into_iter().collect();
                    }
                }
            }
            MouseEventKind::Up(button) => {
                if let Some(terminal) = self.pressed_in_program(button) {
                    if let Some(press) = &mut self.program_press {
                        press.buttons.retain(|it| *it != button);
                    }
                    return self.send_mouse(&terminal, mouse);
                }
                if button == MouseButton::Left {
                    if let Some(selecting) = self.selecting.take() {
                        return self.end_selection(selecting, at);
                    }
                    return self.drop_border(at).into_iter().collect();
                }
            }
            MouseEventKind::Moved => return self.send_if_wanted(mouse),
        }
        Vec::new()
    }

    fn press(&mut self, mouse: MouseEvent, button: MouseButton) -> Vec<Effect> {
        let at = Position::new(mouse.column, mouse.row);
        let terminal = render::terminal_at(&self.view(), self.size, at);
        // A click that gives a Pane the focus is not its program's.
        let had_focus = terminal.is_some() && terminal.as_ref() == self.focused_terminal();
        let mut effects = Vec::new();
        if button == MouseButton::Left {
            self.notice = None;
            self.quit_asked = None;
            self.resizing = false;
            self.drag = None;
            self.program_press = None;
            self.selecting = None;
            let hit = render::hit(&self.view(), self.size, at);
            // Only now, since what is under the search moves up when that goes.
            self.page_state.is_searching = false;
            let on_conversation = match hit {
                Some(Hit::Conversation | Hit::Block(_)) => Some(false),
                Some(Hit::OpenOrFold(_)) => Some(true),
                _ => None,
            };
            match hit {
                Some(Hit::Border(border, pane)) => self.grab_border(border, pane, at),
                Some(hit) => effects = self.click(hit),
                None => {}
            }
            self.start_selecting(mouse, terminal.as_ref(), on_conversation);
        }
        if let Some(terminal) = terminal.filter(|it| had_focus && self.wants_mouse(it, mouse)) {
            match &mut self.program_press {
                Some(press) if press.terminal == terminal => press.buttons.push(button),
                _ => {
                    let buttons = vec![button];
                    self.program_press = Some(ProgramPress {
                        terminal: terminal.clone(),
                        buttons,
                    });
                }
            }
            effects.extend(self.send_mouse(&terminal, mouse));
        }
        effects
    }

    /// Takes a press of the left button on a Terminal's screen or on the conversation, which may
    /// begin a selection. A second one at once selects the word there, and a third the line.
    /// `on_conversation` says whether it is on the conversation, and if so whether it opened or
    /// folded a block.
    fn start_selecting(
        &mut self,
        mouse: MouseEvent,
        terminal: Option<&TerminalId>,
        on_conversation: Option<bool>,
    ) {
        let at = Position::new(mouse.column, mouse.row);
        let on = match terminal {
            // What its program gets is not for `stead` to select.
            Some(id) if self.focused_terminal() == Some(id) && !self.wants_mouse(id, mouse) => {
                Some(CopySource::Terminal(id.clone()))
            }
            Some(_) => None,
            None => on_conversation
                .and(Some(CopySource::Conversation))
                .filter(|on| render::copy_mode_area(&self.view(), self.size, on).contains(at)),
        };
        let has_toggled = on_conversation == Some(true);
        let before = self.last_click.take();
        let Some(on) = on else {
            return;
        };
        let again = before.filter(|before| {
            let passed = match (before.time, self.now) {
                (Some(then), Some(now)) => now.unix_millis() - then.unix_millis(),
                _ => 0,
            };
            before.at == at && u128::try_from(passed).is_ok_and(|it| it <= CLICK_TIME.as_millis())
        });
        // A row that opens or folds does that with every click.
        let unit = match again.map(|before| before.unit) {
            _ if has_toggled => Unit::Character,
            Some(Unit::Character) => Unit::Word,
            Some(Unit::Word) => Unit::Line,
            Some(Unit::Line) | None => Unit::Character,
        };
        self.last_click = Some(Click {
            at,
            time: self.now,
            unit,
        });
        let mut selecting = Selecting {
            on,
            at,
            unit,
            has_toggled,
            started: None,
        };
        if unit != Unit::Character {
            selecting.started = self.select_from(&selecting);
        }
        self.selecting = Some(selecting);
    }

    /// Selects from where the button was pressed, in copy mode, which it starts if it is not on
    /// already. Returns whether it did so, or `None` if there is nothing to select.
    fn select_from(&mut self, selecting: &Selecting) -> Option<bool> {
        let on = &selecting.on;
        let is_on = self.copying.as_ref().is_some_and(|it| it.on == *on);
        if !is_on && !self.enter_copy_mode(on.clone(), self.focus, DRAG_REACH) {
            return None;
        }
        let at = self.place_of(on, selecting.at)?;
        let copying = self.copying.as_mut()?;
        copying.mode.select_at(&*copying.lines, at, selecting.unit);
        Some(!is_on)
    }

    /// The place in copy mode's lines of what is at `at` on the screen, or nearest to it.
    fn place_of(&self, on: &CopySource, at: Position) -> Option<LinePosition> {
        let area = render::copy_mode_area(&self.view(), self.size, on);
        let copying = self.copying.as_ref().filter(|it| it.on == *on)?;
        if area.is_empty() {
            return None;
        }
        let column = at.x.clamp(area.x, area.right() - 1) - area.x;
        let row = at.y.clamp(area.y, area.bottom() - 1) - area.y;
        Some(copying.mode.place(row, column))
    }

    /// Takes the end of the selection to where the mouse is now.
    fn drag_selection(&mut self, at: Position) {
        // What has come over it meanwhile takes the mouse.
        if self.popup.is_some() {
            self.selecting = None;
        }
        let Some(mut selecting) = self.selecting.take() else {
            return;
        };
        self.last_click = None;
        // A word or a line stays as it is.
        if selecting.unit == Unit::Character {
            if selecting.started.is_none() && at != selecting.at {
                if std::mem::take(&mut selecting.has_toggled) {
                    self.open_or_fold_block();
                }
                selecting.started = self.select_from(&selecting);
            }
            if selecting.started.is_some()
                && let Some(to) = self.place_of(&selecting.on, at)
                && let Some(copying) = &mut self.copying
            {
                copying.mode.drag_to(&*copying.lines, to);
            }
        }
        self.selecting = Some(selecting);
    }

    /// Copies what is selected once the button is up, and leaves copy mode.
    fn end_selection(&mut self, selecting: Selecting, at: Position) -> Vec<Effect> {
        let Some(entered) = selecting.started else {
            return Vec::new();
        };
        let is_dragged = selecting.unit == Unit::Character;
        let to = self.place_of(&selecting.on, at).filter(|_| is_dragged);
        // A key may have ended copy mode meanwhile.
        let copying = self.copying.as_mut().filter(|it| it.on == selecting.on);
        let Some(copying) = copying else {
            return Vec::new();
        };
        if let Some(to) = to {
            copying.mode.drag_to(&*copying.lines, to);
        }
        let mut outcomes = copying.mode.copy_selection(&*copying.lines);
        // One that the mouse started ends even with nothing to copy.
        if entered && !outcomes.contains(&Outcome::Leave) {
            outcomes.push(Outcome::Leave);
        }
        self.carry_out_copy_mode(outcomes)
    }

    /// The Terminal whose program got the press of this button, while it is held.
    fn pressed_in_program(&self, button: MouseButton) -> Option<TerminalId> {
        let press = self.program_press.as_ref()?;
        press
            .buttons
            .contains(&button)
            .then(|| press.terminal.clone())
    }

    /// Whether this mouse event over a Terminal's screen is for its program: it has the focus and
    /// asked for the mouse, what shows is its own screen, and Shift doesn't keep the mouse for
    /// `stead`.
    fn wants_mouse(&self, id: &TerminalId, mouse: MouseEvent) -> bool {
        let tracks = || {
            self.mirror_of(id).is_some_and(|mirror| {
                let modes = mirror.modes().ok();
                modes.is_some_and(|modes| modes.mouse_tracking != MouseTracking::None)
                    && mirror.scrolled() == 0
            })
        };
        !mouse.modifiers.contains(KeyModifiers::SHIFT)
            && self.focused_terminal() == Some(id)
            && !matches!(self.view().pane_state(id), PaneState::Ended { .. })
            && self
                .view()
                .copying_on(&CopySource::Terminal(id.clone()))
                .is_none()
            && tracks()
    }

    /// Sends the program under the mouse an event that no press led to, if it is for it.
    fn send_if_wanted(&mut self, mouse: MouseEvent) -> Vec<Effect> {
        let at = Position::new(mouse.column, mouse.row);
        let terminal = render::terminal_at(&self.view(), self.size, at);
        match terminal.filter(|it| self.wants_mouse(it, mouse)) {
            Some(terminal) => self.send_mouse(&terminal, mouse),
            None => Vec::new(),
        }
    }

    /// Sends a mouse event to a Terminal's program, as far as its modes ask for it, after the keys
    /// that were held back from it. One outside the Terminal's View is at its edge.
    fn send_mouse(&mut self, id: &TerminalId, mouse: MouseEvent) -> Vec<Effect> {
        let on = CopySource::Terminal(id.clone());
        let area = render::copy_mode_area(&self.view(), self.size, &on);
        if area.is_empty() {
            return Vec::new();
        }
        let mouse = MouseEvent {
            column: mouse.column.clamp(area.x, area.right() - 1),
            row: mouse.row.clamp(area.y, area.bottom() - 1),
            ..mouse
        };
        let sent = self.send_input(id, |mirror| terminal_input::mouse(mirror, mouse, area));
        let Some(sent) = sent else {
            return Vec::new();
        };
        self.type_held_keys().into_iter().chain([sent]).collect()
    }

    fn wheel(&mut self, mouse: MouseEvent, up: bool) -> Vec<Effect> {
        let lines = WHEEL_LINES as isize;
        let lines = if up { -lines } else { lines };
        let at = Position::new(mouse.column, mouse.row);
        if self.popup.is_some() {
            self.move_in_popup(if up { -1 } else { 1 });
        } else if self.copying.is_some() {
            self.scroll_copy_mode(lines);
            // The end of a selection stays under the mouse.
            if self.selecting.is_some() {
                self.drag_selection(at);
            }
        } else if let Some(terminal) = render::terminal_at(&self.view(), self.size, at) {
            return self.wheel_over_terminal(&terminal, mouse, lines);
        } else if self.is_covered() {
            // What it covers doesn't move.
        } else if self.shows_sheet() {
            self.scroll_sheet(lines);
        } else if self.focus == Focus::Page {
            let to = if up { Move::Previous } else { Move::Next };
            self.move_on_page(to);
        } else if self.tab_id().is_some() {
            // The conversation doesn't show.
        } else if up {
            self.scroll_up(WHEEL_LINES);
        } else {
            self.scroll_down(WHEEL_LINES);
        }
        Vec::new()
    }

    /// Turns the wheel over a Terminal's screen. A program that asked for the mouse gets it. On the
    /// alternate screen, which has no scrollback, it may get arrow keys. Otherwise the screen
    /// scrolls back, which lasts until it is at the bottom again, and meanwhile the keys are still
    /// the program's.
    fn wheel_over_terminal(
        &mut self,
        id: &TerminalId,
        mouse: MouseEvent,
        lines: isize,
    ) -> Vec<Effect> {
        let has_focus = self.focused_terminal() == Some(id);
        // Its modes are still those of a program that is gone.
        let has_ended = matches!(self.view().pane_state(id), PaneState::Ended { .. });
        let Some(mirror) = self.mirror_of(id) else {
            return Vec::new();
        };
        let Ok(modes) = mirror.modes() else {
            return Vec::new();
        };
        // Scrolled back, it is `stead`'s until it is at the bottom again.
        if mirror.scrolled() == 0 && !has_ended {
            let is_tracked = modes.mouse_tracking != MouseTracking::None
                && !mouse.modifiers.contains(KeyModifiers::SHIFT);
            if is_tracked {
                return self.send_if_wanted(mouse);
            }
            if modes.alternate_screen {
                if !has_focus || !modes.alternate_scroll {
                    return Vec::new();
                }
                let arrow = if lines < 0 {
                    KeyCode::Up
                } else {
                    KeyCode::Down
                };
                let arrows = [KeyEvent::from(arrow); WHEEL_LINES];
                let held = self.type_held_keys();
                return held.into_iter().chain(self.type_keys(&arrows)).collect();
            }
        }
        self.scroll_terminal(id, lines);
        Vec::new()
    }

    fn click(&mut self, hit: Hit) -> Vec<Effect> {
        match hit {
            Hit::SidebarButton => return self.toggle_sidebar(),
            Hit::ProjectPill => self.open_picker(PickerKind::Projects),
            Hit::Sidebar(entry) => return self.open_entry(entry),
            Hit::Toggle(toggle) => return self.toggle(toggle),
            Hit::NeedsYou => return self.show(View::NeedsYou),
            Hit::Help => self.toggle_help(),
            Hit::Tip => self.tip = None,
            Hit::Conversation => self.set_focus(Focus::Conversation),
            Hit::Block(block) => self.put_cursor_on(block),
            Hit::OpenOrFold(block) => {
                self.put_cursor_on(block);
                self.open_or_fold_block();
            }
            Hit::ImplementPlan => return self.implement_plan(),
            Hit::TurnDiff => {
                self.panel = true;
                self.set_focus(Focus::Panel);
            }
            Hit::Thread(id) => return self.open_thread_anywhere(&id),
            Hit::Composer => self.set_focus(Focus::Composer),
            Hit::Pane(pane) | Hit::Border(_, pane) => self.focus_pane_here(pane),
            Hit::Page(part) => return self.click_page(part),
            Hit::CloseSheet => self.page_state.sheet = None,
            Hit::Choice(choice) => return self.choose(choice),
            Hit::FilterOption(at) => return self.toggle_filter(at).into_iter().collect(),
            Hit::Popup => {}
            Hit::OutsidePopup => self.close_popup(),
        }
        Vec::new()
    }
}
