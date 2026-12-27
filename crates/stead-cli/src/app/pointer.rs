//! What the mouse does. [`render::hit`] says what is under it, from the same layout that drew it.

use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Position;
use stead_protocol::thread_log::ThreadId;

use super::outline::Move;
use super::popup::{Choice, PickerKind};
use super::sidebar::Entry;
use super::{App, Effect, Focus, Toggle};
use crate::config::View;
use crate::geometry::{Border, Pane};
use crate::render;
use crate::render::folding::BlockId;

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

impl App {
    pub(super) fn mouse(&mut self, mouse: MouseEvent) -> Vec<Effect> {
        match mouse.kind {
            MouseEventKind::ScrollUp => self.wheel(true),
            MouseEventKind::ScrollDown => self.wheel(false),
            MouseEventKind::Down(MouseButton::Left) => {
                self.notice = None;
                self.quit_asked = None;
                self.resizing = false;
                self.drag = None;
                let at = Position::new(mouse.column, mouse.row);
                let hit = render::hit(&self.view(), self.size, at);
                // Only now, since what is under the search moves up when that goes.
                self.page_state.is_searching = false;
                match hit {
                    Some(Hit::Border(border, pane)) => self.grab_border(border, pane, at),
                    Some(hit) => return self.click(hit),
                    None => {}
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let at = Position::new(mouse.column, mouse.row);
                return self.drag_border(at).into_iter().collect();
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let at = Position::new(mouse.column, mouse.row);
                return self.drop_border(at).into_iter().collect();
            }
            _ => {}
        }
        Vec::new()
    }

    fn wheel(&mut self, up: bool) {
        let lines = WHEEL_LINES as isize;
        let lines = if up { -lines } else { lines };
        if self.popup.is_some() {
            self.move_in_popup(if up { -1 } else { 1 });
        } else if self.copying.is_some() {
            self.scroll_copy_mode(lines);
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
