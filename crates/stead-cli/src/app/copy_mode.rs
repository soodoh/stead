//! Copy mode and quick select, on the focused Terminal or on the conversation.
//!
//! Both work on the lines as they were when they began, so nothing moves under the cursor or the
//! labels while a program or an agent goes on. What came meanwhile shows once the user leaves.

use ratatui::crossterm::event::KeyEvent;
use ratatui::layout::Size;
use stead_protocol::terminal::TerminalId;

use super::{App, Effect, Focus, PaneState, ViewState};
use crate::copy_mode::{CopyMode, LineSource, Outcome, Position, Search, Start};
use crate::quick_select::QuickSelect;
use crate::render;
use crate::render::conversation;

/// How many lines before and after those that show a Terminal gives quick select, for what wraps
/// onto the screen or off it.
const WRAP_REACH: u32 = 200;

/// What copy mode or quick select is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopySource {
    Terminal(TerminalId),
    Conversation,
}

/// Which of the two is on.
#[derive(Debug)]
pub(crate) enum Mode {
    Copy(CopyMode),
    QuickSelect(QuickSelect),
}

/// Copy mode or quick select, and the lines it is on.
#[derive(Debug)]
pub(crate) struct Copying {
    pub(crate) on: CopySource,
    pub(crate) lines: Box<dyn LineSource>,
    pub(crate) mode: Mode,
    /// The region that gets the focus back.
    back: Focus,
}

/// The lines of what is copied from, and what is on the screen of them. A Terminal may fail to give
/// its lines.
type Lines = Result<(Box<dyn LineSource>, Start), stead_vt::Error>;

impl<'a> ViewState<'a> {
    /// Whether copy mode or quick select is on, and which.
    pub(crate) fn line_mode(&self) -> Option<&'a Mode> {
        self.copying.map(|copying| &copying.mode)
    }

    /// Copy mode or quick select, if it is on this.
    pub(crate) fn copying_on(&self, on: &CopySource) -> Option<&'a Copying> {
        self.copying.filter(|copying| copying.on == *on)
    }
}

impl App {
    /// Starts copy mode: on the Terminal that has the focus or whose Tab is open, or else on the
    /// conversation.
    pub(super) fn start_copy_mode(&mut self) {
        self.start_on_screen(|app, on, back| app.enter_copy_mode(on, back, None));
    }

    /// Starts quick select, on the same.
    pub(super) fn start_quick_select(&mut self) {
        self.start_on_screen(Self::enter_quick_select);
    }

    /// Picks what to copy from, and gives it to `enter`, which returns false if there are no lines.
    /// Nothing happens while copy mode or quick select is on.
    fn start_on_screen(&mut self, enter: impl FnOnce(&mut Self, CopySource, Focus) -> bool) {
        if self.copying.is_some() {
            return;
        }
        let back = self.focus;
        if back != Focus::Terminal && !self.is_covered() {
            if self.thread.is_none() {
                return self
                    .inform("There is no conversation or Terminal here to copy from".into());
            }
            self.set_focus(match self.region_of_tab() {
                Focus::Terminal => Focus::Terminal,
                Focus::Placeholder => {
                    return self.inform("There is nothing to copy here".to_owned());
                }
                _ => Focus::Conversation,
            });
        }
        let on = match self.focused_terminal() {
            Some(id) => CopySource::Terminal(id.clone()),
            None if self.terminal_popup.is_some() => {
                return self.inform("There is nothing to copy yet".to_owned());
            }
            None => CopySource::Conversation,
        };
        if !enter(self, on, back) {
            self.set_focus(back);
            self.inform("There is nothing to copy yet".to_owned());
        }
    }

    /// The lines of `on`, if there are any, for a screen of this size. A Terminal gives only those
    /// that show and up to `reach` around them.
    fn lines_of(&self, on: &CopySource, size: Size, reach: u32) -> Option<Lines> {
        let view = self.view();
        match on {
            CopySource::Terminal(id) => match view.pane_state(id) {
                PaneState::Running(mirror)
                | PaneState::Ended {
                    mirror: Some(mirror),
                    ..
                } => {
                    let lines = mirror.lines_around(size.height, reach);
                    Some(lines.map(|(lines, start)| (Box::new(lines) as _, start)))
                }
                _ => None,
            },
            CopySource::Conversation => {
                let (lines, start) = conversation::lines(&view, size);
                (lines.line_count() > 0).then(|| Ok((Box::new(lines) as _, start)))
            }
        }
    }

    /// Starts copy mode on the lines of `on`, and returns false if there are none. For the mouse,
    /// a Terminal gives only the lines that show and up to `reach` around them, and the cursor
    /// starts at the left, so that nothing moves sideways under the mouse.
    pub(super) fn enter_copy_mode(
        &mut self,
        on: CopySource,
        back: Focus,
        reach: Option<u32>,
    ) -> bool {
        let size = render::copy_mode_size(&self.view(), self.size, &on);
        match self.lines_of(&on, size, reach.unwrap_or(u32::MAX)) {
            Some(Ok((lines, mut start))) => {
                if reach.is_some() {
                    start.cursor = Position {
                        line: start.top,
                        column: 0,
                    };
                }
                let mode = Mode::Copy(CopyMode::new(&*lines, size, start));
                self.copying = Some(Copying {
                    on,
                    lines,
                    mode,
                    back,
                });
                true
            }
            Some(Err(error)) => {
                self.fail(error.to_string());
                true
            }
            None => false,
        }
    }

    /// Starts quick select on what shows of `on`, and returns false if it has no lines.
    fn enter_quick_select(&mut self, on: CopySource, back: Focus) -> bool {
        let size = render::copy_mode_size(&self.view(), self.size, &on);
        match self.lines_of(&on, size, WRAP_REACH) {
            Some(Ok((lines, mut start))) => {
                // Without the conversation's cursor, the one that shows is below it.
                if on == CopySource::Conversation && back != Focus::Conversation {
                    let bottom = start.top + usize::from(size.height).saturating_sub(1);
                    start.cursor = Position {
                        line: bottom.min(lines.line_count().saturating_sub(1)),
                        column: 0,
                    };
                }
                let quick = QuickSelect::new(&*lines, size, start);
                if quick.matches().is_empty() {
                    self.set_focus(back);
                    self.inform("Nothing to quick select here".to_owned());
                } else {
                    let mode = Mode::QuickSelect(quick);
                    self.copying = Some(Copying {
                        on,
                        lines,
                        mode,
                        back,
                    });
                }
                true
            }
            Some(Err(error)) => {
                self.fail(error.to_string());
                true
            }
            None => false,
        }
    }

    /// Ends quick select, if it is on.
    pub(super) fn end_quick_select(&mut self) {
        if self.is_quick_selecting() {
            self.leave_copying();
        }
    }

    pub(super) fn is_quick_selecting(&self) -> bool {
        let mode = self.copying.as_ref().map(|it| &it.mode);
        matches!(mode, Some(Mode::QuickSelect(_)))
    }

    /// Copy mode and its lines, if it is copy mode that is on.
    pub(super) fn copy_mode_mut(&mut self) -> Option<(&dyn LineSource, &mut CopyMode)> {
        let Copying { lines, mode, .. } = self.copying.as_mut()?;
        match mode {
            Mode::Copy(mode) => Some((&**lines, mode)),
            Mode::QuickSelect(_) => None,
        }
    }

    /// Whether what copy mode searches for is being typed.
    pub(super) fn is_typing_in_copy_mode(&self) -> bool {
        let search = self.copying.as_ref().and_then(|it| match &it.mode {
            Mode::Copy(mode) => mode.search(),
            Mode::QuickSelect(_) => None,
        });
        search.is_some_and(Search::is_typing)
    }

    /// Gives copy mode or quick select a key.
    pub(super) fn copy_mode_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(copying) = &mut self.copying else {
            return Vec::new();
        };
        let outcomes = match &mut copying.mode {
            Mode::Copy(mode) => mode.key(&*copying.lines, key),
            Mode::QuickSelect(quick) => quick.key(key),
        };
        self.carry_out_copy_mode(outcomes)
    }

    /// Carries out what copy mode or quick select wants done.
    pub(super) fn carry_out_copy_mode(&mut self, outcomes: Vec<Outcome>) -> Vec<Effect> {
        let mut effects = Vec::new();
        for outcome in outcomes {
            match outcome {
                Outcome::Copy(text) => {
                    effects.push(Effect::Copy(text));
                    self.inform("Copied".to_owned());
                }
                Outcome::Paste(text) => match self.focused_terminal() {
                    Some(id) if self.shows_as_ended(id) => {
                        self.inform("Nothing was pasted: the program has ended".to_owned());
                    }
                    Some(_) => effects.extend(self.paste_in_terminal(&text)),
                    None => {
                        if !self.paste_in_question(&text) {
                            self.composer_mut().insert(&text);
                        }
                    }
                },
                Outcome::Leave => self.leave_copying(),
                Outcome::Tell(why) => self.inform(why.to_owned()),
            }
        }
        effects
    }

    /// Ends copy mode or quick select, and gives the focus back.
    fn leave_copying(&mut self) {
        // A Terminal over the View didn't take the focus from what it covers.
        if let Some(copying) = self.copying.take()
            && !self.is_covered()
        {
            self.set_focus(copying.back);
        }
    }

    /// Writes pasted text in what copy mode searches for.
    pub(super) fn paste_in_copy_mode(&mut self, text: &str) {
        if let Some((lines, mode)) = self.copy_mode_mut() {
            mode.paste(lines, text);
        }
    }

    /// Scrolls copy mode down by this many lines, or up.
    pub(super) fn scroll_copy_mode(&mut self, lines: isize) {
        if let Some((source, mode)) = self.copy_mode_mut() {
            mode.scroll(source, lines);
        }
    }

    /// Fits copy mode to the room there is now, or ends it or quick select if what it is on has
    /// gone. Quick select also ends once its labels are no longer those of what shows.
    pub(super) fn fit_copy_mode(&mut self) {
        let Some(copying) = &self.copying else {
            return;
        };
        let is_there = match &copying.on {
            CopySource::Terminal(id) => self.focused_terminal() == Some(id),
            CopySource::Conversation => self.focus == Focus::Conversation && self.thread.is_some(),
        };
        let size = render::copy_mode_size(&self.view(), self.size, &copying.on);
        if !is_there {
            self.copying = None;
            return;
        }
        match &copying.mode {
            // The conversation also gets lower for live output, which hides only its end.
            Mode::QuickSelect(quick)
                if quick.size().width != size.width
                    || copying.on != CopySource::Conversation
                        && quick.size().height != size.height =>
            {
                self.leave_copying();
            }
            Mode::QuickSelect(_) => {}
            Mode::Copy(_) => {
                if let Some((lines, mode)) = self.copy_mode_mut() {
                    mode.resize(lines, size);
                }
            }
        }
    }
}
