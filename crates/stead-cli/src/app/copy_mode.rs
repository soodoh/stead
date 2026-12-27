//! Copy mode on the focused Terminal or on the conversation.
//!
//! It works on the lines as they were when it began, so nothing moves under the cursor while a
//! program or an agent goes on. What came meanwhile shows once the user leaves.

use ratatui::crossterm::event::KeyEvent;
use stead_protocol::terminal::TerminalId;

use super::{App, Effect, Focus, PaneState, ViewState};
use crate::copy_mode::{CopyMode, LineSource, Outcome, Position, Search};
use crate::render;
use crate::render::conversation;

/// What copy mode is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopySource {
    Terminal(TerminalId),
    Conversation,
}

/// Copy mode, and the lines it is on.
#[derive(Debug)]
pub(crate) struct Copying {
    pub(crate) on: CopySource,
    pub(crate) lines: Box<dyn LineSource>,
    pub(crate) mode: CopyMode,
    /// The region that gets the focus back.
    back: Focus,
}

impl<'a> ViewState<'a> {
    /// Whether copy mode is on.
    pub(crate) fn is_copying(&self) -> bool {
        self.copying.is_some()
    }

    /// Copy mode, if it is on this.
    pub(crate) fn copying_on(&self, on: &CopySource) -> Option<&'a Copying> {
        self.copying.filter(|copying| copying.on == *on)
    }
}

impl App {
    /// Starts copy mode: on the Terminal that has the focus or whose Tab is open, or else on the
    /// conversation.
    pub(super) fn start_copy_mode(&mut self) {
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
        if !self.enter_copy_mode(on, back, None) {
            self.set_focus(back);
            self.inform("There is nothing to copy yet".to_owned());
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
        let view = self.view();
        let size = render::copy_mode_size(&view, self.size, &on);
        let started: Option<Result<(Box<dyn LineSource>, _), _>> = match &on {
            CopySource::Terminal(id) => match view.pane_state(id) {
                PaneState::Running(mirror)
                | PaneState::Ended {
                    mirror: Some(mirror),
                    ..
                } => {
                    let lines = mirror.lines_around(size.height, reach.unwrap_or(u32::MAX));
                    Some(lines.map(|(lines, start)| (Box::new(lines) as _, start)))
                }
                _ => None,
            },
            CopySource::Conversation => {
                let (lines, start) = conversation::lines(&view, size);
                (lines.line_count() > 0).then(|| Ok((Box::new(lines) as _, start)))
            }
        };
        match started {
            Some(Ok((lines, mut start))) => {
                if reach.is_some() {
                    start.cursor = Position {
                        line: start.top,
                        column: 0,
                    };
                }
                let mode = CopyMode::new(&*lines, size, start);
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

    /// Whether what copy mode searches for is being typed.
    pub(super) fn is_typing_in_copy_mode(&self) -> bool {
        let search = self.copying.as_ref().and_then(|it| it.mode.search());
        search.is_some_and(Search::is_typing)
    }

    /// Gives copy mode a key.
    pub(super) fn copy_mode_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(copying) = &mut self.copying else {
            return Vec::new();
        };
        let outcomes = copying.mode.key(&*copying.lines, key);
        self.carry_out_copy_mode(outcomes)
    }

    /// Carries out what copy mode wants done.
    pub(super) fn carry_out_copy_mode(&mut self, outcomes: Vec<Outcome>) -> Vec<Effect> {
        let mut effects = Vec::new();
        for outcome in outcomes {
            match outcome {
                Outcome::Copy(text) => {
                    effects.push(Effect::Copy(text));
                    self.inform("Copied".to_owned());
                }
                Outcome::Paste(text) if self.focused_terminal().is_some() => {
                    effects.extend(self.paste_in_terminal(&text));
                }
                Outcome::Paste(text) => self.composer_mut().insert(&text),
                Outcome::Leave => {
                    // A Terminal over the View didn't take the focus from what it covers.
                    if let Some(copying) = self.copying.take()
                        && !self.is_covered()
                    {
                        self.set_focus(copying.back);
                    }
                }
                Outcome::Tell(why) => self.inform(why.to_owned()),
            }
        }
        effects
    }

    /// Writes pasted text in what copy mode searches for.
    pub(super) fn paste_in_copy_mode(&mut self, text: &str) {
        if let Some(copying) = &mut self.copying {
            copying.mode.paste(&*copying.lines, text);
        }
    }

    /// Scrolls copy mode down by this many lines, or up.
    pub(super) fn scroll_copy_mode(&mut self, lines: isize) {
        if let Some(copying) = &mut self.copying {
            copying.mode.scroll(&*copying.lines, lines);
        }
    }

    /// Fits copy mode to the room there is now, or ends it if what it is on has gone.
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
        } else if let Some(copying) = &mut self.copying {
            copying.mode.resize(&*copying.lines, size);
        }
    }
}
