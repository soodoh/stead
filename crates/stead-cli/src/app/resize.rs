//! Moving the borders of a terminal Tab's Panes: by key, mostly in resize mode, and by dragging
//! them with the mouse. Either way it changes the weights of a split in the layout, which every
//! Device shares.
//!
//! The conversation's Pane has a fixed share of its Tab, so its border doesn't move.

use ratatui::layout::Position;
use stead_protocol::layout::{LayoutOp, SplitDirection};

use super::{App, Effect, NEEDS_NEWER};
use crate::geometry::{Border, Direction, Pane};
use crate::keymap::Action;
use crate::render;

/// A press of the left button on a border, which drags it until the button is up again.
#[derive(Debug)]
pub(crate) struct BorderDrag {
    border: Border,
    /// The Pane that the border is part of, which a click there focuses.
    pane: Pane,
    from: Position,
    /// Whether the mouse has left `from`, so that it is no click.
    has_moved: bool,
}

/// Which way an action moves a border, and by how many columns or rows, if it moves one.
pub(super) fn resize_of(action: Action) -> Option<(Direction, u16)> {
    Some(match action {
        Action::ResizeLeft => (Direction::Left, 1),
        Action::ResizeDown => (Direction::Down, 1),
        Action::ResizeUp => (Direction::Up, 1),
        Action::ResizeRight => (Direction::Right, 1),
        Action::ResizeLeftBy5 => (Direction::Left, 5),
        Action::ResizeDownBy5 => (Direction::Down, 5),
        Action::ResizeUpBy5 => (Direction::Up, 5),
        Action::ResizeRightBy5 => (Direction::Right, 5),
        _ => return None,
    })
}

impl App {
    /// Turns resize mode on, if the open Tab has a border that can move.
    pub(super) fn start_resize_mode(&mut self) {
        if let Some(why_not) = self.why_not_resize() {
            return self.inform(why_not.to_owned());
        }
        // From the sidebar, the keys are the Tab's again.
        self.set_focus(self.last_region());
        // Its keys would come first.
        self.copying = None;
        self.resizing = true;
    }

    /// Ends resize mode once there is nothing left to move, such as on a screen that has become
    /// narrow, or after another Device closed the Pane beside.
    pub(super) fn check_resize_mode(&mut self) {
        if self.resizing && self.why_not_resize().is_some() {
            self.resizing = false;
        }
    }

    /// Why no border of the open Tab can move, if none can.
    fn why_not_resize(&self) -> Option<&'static str> {
        let view = self.view();
        if view.is_on_unknown_tab() {
            Some(NEEDS_NEWER)
        } else if view.tab_id().is_none() && view.conversation_pane().is_some() {
            Some("The conversation's Pane has a fixed size")
        } else if view.terminals_of_tab().len() < 2 {
            Some("There is no border to move")
        } else if view.shows_one_pane(render::is_narrow(self.size)) {
            Some("Only one Pane shows, so there is no border to move")
        } else {
            None
        }
    }

    /// Moves a border of the focused Pane by this many columns or rows.
    pub(super) fn resize_pane(&mut self, towards: Direction, cells: u16) -> Option<Effect> {
        // A key may be bound that resizes outside resize mode.
        if let Some(why_not) = self.why_not_resize() {
            self.inform(why_not.to_owned());
            return None;
        }
        let cells = i32::from(cells);
        let (split, by) = match towards {
            Direction::Left => (SplitDirection::Beside, -cells),
            Direction::Right => (SplitDirection::Beside, cells),
            Direction::Up => (SplitDirection::Below, -cells),
            Direction::Down => (SplitDirection::Below, cells),
        };
        let view = self.view();
        let Pane::Terminal(pane) = view.focused_pane() else {
            return None;
        };
        let geometry = render::tab_geometry(&view, self.size)?;
        let border = geometry.border_of(view.tab_id(), &pane, split)?;
        let resize = geometry.move_border(view.tab_id(), &border, by)?;
        self.edit_layout(resize)
    }

    /// Takes hold of the border under the mouse.
    pub(super) fn grab_border(&mut self, border: Border, pane: Pane, at: Position) {
        self.drag = Some(BorderDrag {
            border,
            pane,
            from: at,
            has_moved: false,
        });
    }

    /// Moves the border that is held to where the mouse is now.
    pub(super) fn drag_border(&mut self, at: Position) -> Option<Effect> {
        // What has come over it meanwhile takes the mouse.
        if self.popup.is_some() || self.is_covered() {
            self.drag = None;
        }
        let drag = self.drag.as_mut()?;
        drag.has_moved |= at != drag.from;
        if !drag.has_moved {
            return None;
        }
        let border = drag.border.clone();
        let resize = self.drag_edit(&border, at)?;
        self.edit_layout(resize)
    }

    /// Lets go of the border. A press and release without a move is a click on its Pane.
    pub(super) fn drop_border(&mut self, at: Position) -> Option<Effect> {
        let effect = self.drag_border(at);
        if let Some(drag) = self.drag.take()
            && !drag.has_moved
        {
            self.focus_pane_here(drag.pane);
        }
        effect
    }

    /// The edit that has this border follow the mouse to `at`.
    fn drag_edit(&self, border: &Border, at: Position) -> Option<LayoutOp> {
        let view = self.view();
        let geometry = render::tab_geometry(&view, self.size)?;
        geometry.drag_border(view.tab_id(), border, at)
    }
}
