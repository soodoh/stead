//! The popup: a Terminal that floats over the View, of which there is at most one. It is
//! ephemeral, so it is in no layout, and closing it kills its program.
//!
//! It takes every key but `stead`'s own for closing, help, copy mode, quick select and quitting,
//! and a click outside it doesn't close it, since that would kill the program.

use stead_protocol::project::ProjectId;
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::terminal::{TerminalId, TerminalOnExit, TerminalOpen};

use super::index::TerminalState;
use super::launch::Launch;
use super::{App, Effect, Exit, ViewState};
use crate::config::ProjectKey;
use crate::connect::EnvironmentName;
use crate::keymap::{Action, Context};

/// Where a popup's command runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PopupPlace {
    /// Where the user is: in the open Thread's directory, or else at the root of the open
    /// Project, or else in `$HOME`.
    Here,
    /// In a directory of an Environment, or else in its `$HOME`, outside any Project.
    Directory {
        /// The Environment.
        environment: EnvironmentName,
        /// An absolute path on it.
        cwd: Option<String>,
    },
}

/// The open popup.
#[derive(Debug)]
pub(crate) struct TerminalPopup {
    pub(crate) title: String,
    on_exit: TerminalOnExit,
    /// The key of the `[[keys.command]]` that opened it.
    opened_by: Option<String>,
    terminal: PopupTerminal,
}

#[derive(Debug)]
enum PopupTerminal {
    /// Steady hasn't answered this request yet.
    Opening(RequestBody),
    Open {
        id: TerminalId,
        /// Whether the index has had its record. Only then does a missing record say that it has
        /// ended.
        is_listed: bool,
    },
}

impl TerminalPopup {
    /// Its Terminal, once Steady has opened it.
    pub(crate) fn terminal(&self) -> Option<&TerminalId> {
        match &self.terminal {
            PopupTerminal::Opening(_) => None,
            PopupTerminal::Open { id, .. } => Some(id),
        }
    }
}

impl ViewState<'_> {
    /// Whether something lies over the shell, which then has no cursor.
    pub(crate) fn is_overlaid(&self) -> bool {
        self.popup.is_some() || self.terminal_popup.is_some()
    }
}

impl App {
    /// Opens a popup that runs this and closes when its program exits. While one is open, no other
    /// opens.
    pub fn open_terminal_popup(&mut self, launch: Launch, place: PopupPlace) -> Vec<Effect> {
        let effects = if self.full_screen.is_some() {
            Vec::new()
        } else if self.terminal_popup.is_some() {
            self.say_a_popup_is_open();
            Vec::new()
        } else {
            self.popup_with(launch, place, TerminalOnExit::Close, None)
        };
        self.after_call(effects)
    }

    /// Opens a popup, while none is open.
    pub(super) fn popup_with(
        &mut self,
        launch: Launch,
        place: PopupPlace,
        on_exit: TerminalOnExit,
        opened_by: Option<String>,
    ) -> Vec<Effect> {
        let title = launch.title().to_owned();
        let mut open = TerminalOpen {
            ephemeral: true,
            ..launch.open(on_exit)
        };
        match place {
            PopupPlace::Here => self.place_here(&mut open),
            PopupPlace::Directory { environment, cwd } => {
                if environment != self.environment {
                    self.not_yet(&format!("A popup on {environment}"));
                    return Vec::new();
                }
                open.cwd = cwd;
            }
        }
        // The keys pressed so far are for what had the focus until now.
        let held = self.type_held_keys();
        // What was under way behind it would take its keys.
        self.close_popup();
        self.close_find();
        self.page_state.is_searching = false;
        self.copying = None;
        let request = RequestBody::TerminalOpen(Box::new(open));
        self.terminal_popup = Some(TerminalPopup {
            title,
            on_exit,
            opened_by,
            terminal: PopupTerminal::Opening(request.clone()),
        });
        held.into_iter().chain(self.ask_once(request)).collect()
    }

    /// Has the popup's Terminal belong to the open Thread, or else to the open Project.
    fn place_here(&self, open: &mut TerminalOpen) {
        if let Some(thread) = &self.thread {
            open.thread_id = Some(thread.id.clone());
        } else if let Some(ProjectKey::One { project_id, .. }) = &self.project {
            // A directory that stands in for a Project is none that Steady knows.
            if self.index.is_by_directory() {
                open.cwd = self.index.project_path(project_id);
            } else {
                open.project_id = Some(ProjectId::new(project_id));
            }
        }
    }

    /// Takes Steady's answer to a request that opens a popup's Terminal.
    pub(super) fn popup_answered(
        &mut self,
        open: Box<TerminalOpen>,
        outcome: Outcome,
    ) -> Option<Effect> {
        let request = RequestBody::TerminalOpen(open);
        let popup = self.terminal_popup.as_mut().filter(
            |popup| matches!(&popup.terminal, PopupTerminal::Opening(it) if *it == request),
        );
        match (popup, outcome) {
            (Some(popup), Outcome::Result(ResponseBody::TerminalOpened { terminal_id })) => {
                popup.terminal = PopupTerminal::Open {
                    id: terminal_id,
                    is_listed: false,
                };
                None
            }
            // It was closed before Steady had opened it.
            (None, Outcome::Result(ResponseBody::TerminalOpened { terminal_id })) => {
                self.close_terminal(terminal_id)
            }
            (Some(_), Outcome::Error(error)) => {
                self.terminal_popup = None;
                self.fail(error.message);
                None
            }
            _ => None,
        }
    }

    /// Closes the popup once the index says that its program has exited, unless it stays then.
    pub(super) fn follow_terminal_popup(&mut self) -> Option<Effect> {
        let popup = self.terminal_popup.as_mut()?;
        let PopupTerminal::Open { id, is_listed } = &mut popup.terminal else {
            return None;
        };
        match self.index.terminal(id) {
            Some(record) => {
                *is_listed = true;
                let has_ended = matches!(record.state, TerminalState::Ended(_));
                let is_over = has_ended && popup.on_exit == TerminalOnExit::Close;
                is_over.then(|| self.close_terminal_popup()).flatten()
            }
            None => {
                if *is_listed {
                    self.forget_terminal_popup();
                }
                None
            }
        }
    }

    /// Closes the popup, which kills its program.
    pub(super) fn close_terminal_popup(&mut self) -> Option<Effect> {
        let popup = self.forget_terminal_popup()?;
        // One that is still opening is closed once Steady has answered.
        let terminal_id = popup.terminal()?.clone();
        self.close_terminal(terminal_id)
    }

    /// Takes the popup from the screen.
    pub(super) fn forget_terminal_popup(&mut self) -> Option<TerminalPopup> {
        let popup = self.terminal_popup.take()?;
        // What was under way was for it, unless a full-screen Terminal covers it.
        if self.full_screen.is_none() {
            self.copying = None;
            self.pending = Default::default();
        }
        Some(popup)
    }

    /// What the key of a `[[keys.command]]` does if a popup is open: the one that opened it closes
    /// it, and any other only says that it is there.
    pub(super) fn command_over_popup(&mut self, key: &str) -> Option<Vec<Effect>> {
        let popup = self.terminal_popup.as_ref()?;
        if popup.opened_by.as_deref() == Some(key) {
            return Some(self.close_terminal_popup().into_iter().collect());
        }
        self.say_a_popup_is_open();
        Some(Vec::new())
    }

    pub(super) fn say_a_popup_is_open(&mut self) {
        let key = self
            .loaded
            .keymap
            .key_for(Context::Terminal, Action::ClosePane);
        self.inform(match key {
            Some(key) => format!("A popup is open already: {key} closes it"),
            None => "A popup is open already".to_owned(),
        });
    }

    /// Carries out an action while a popup is open.
    pub(super) fn terminal_popup_action(&mut self, action: Action) -> Vec<Effect> {
        match action {
            Action::ClosePane | Action::CloseTerminal => {
                return self.close_terminal_popup().into_iter().collect();
            }
            Action::Quit => return vec![Effect::Exit(Exit::Quit)],
            Action::Help => self.toggle_help(),
            Action::CopyMode => self.start_copy_mode(),
            Action::QuickSelect => self.start_quick_select(),
            Action::EditScrollback => {
                self.inform("A popup's scrollback can't open in a Tab under it".to_owned());
            }
            // The others act on what it covers, or restart its Terminal, which Steady can't do
            // for an ephemeral one.
            _ => {}
        }
        Vec::new()
    }
}
