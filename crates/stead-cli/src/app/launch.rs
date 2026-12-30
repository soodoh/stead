//! Running a command in a Terminal of its own: in a one-shot Tab, which closes when its program
//! exits, in a popup, or where a `[[keys.command]]` says.
//!
//! Steady runs the command through `terminal.shell -lc` on the Terminal's Environment, so that
//! Environment's own `$EDITOR` and `$PAGER` apply.

use stead_protocol::layout::SplitDirection;
use stead_protocol::terminal::{
    MAX_INPUT_FILE_LEN, NewTabPosition, TerminalInputFile, TerminalOnExit, TerminalOpen,
    TerminalOpenPlacement,
};

use super::tabs::NEEDS_NEWER;
use super::terminal_popup::PopupPlace;
use super::{App, Effect, PaneState};
use crate::keymap::{KeyCommand, OnExit, RunIn};

/// The name of the file that `prefix E` gives the editor.
const SCROLLBACK_FILE: &str = "scrollback.txt";

/// What a one-shot Tab or a popup runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
    command: String,
    /// What a popup is called.
    title: String,
    input_file: Option<TerminalInputFile>,
    /// Whether the input file's path goes after the command, which is a program with its
    /// arguments.
    takes_file_last: bool,
}

impl Launch {
    /// This command line, as `terminal.shell -lc` takes it.
    pub fn command(line: impl Into<String>) -> Self {
        let command = line.into();
        Self {
            title: command.clone(),
            command,
            input_file: None,
            takes_file_last: false,
        }
    }

    /// `$EDITOR`, or else `vi`, with these arguments.
    pub fn editor<'a>(arguments: impl IntoIterator<Item = &'a str>) -> Self {
        Self::program("$EDITOR", "${EDITOR:-vi}", arguments)
    }

    /// `$PAGER`, or else `less -R`, with these arguments.
    pub fn pager<'a>(arguments: impl IntoIterator<Item = &'a str>) -> Self {
        Self::program("$PAGER", "${PAGER:-less -R}", arguments)
    }

    /// The program that the environment variable in `expansion` names, with these arguments.
    fn program<'a>(
        title: &str,
        expansion: &str,
        arguments: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        // `terminal.shell` may be fish, which can't expand it. `sh` gets the login environment
        // from it, and `eval` splits a value such as `code --wait`.
        let mut command = format!(r#"exec /bin/sh -c 'eval "{expansion} \"\$@\""' sh"#);
        for argument in arguments {
            command.push(' ');
            command.push_str(&quoted(argument));
        }
        Self {
            command,
            title: title.to_owned(),
            input_file: None,
            takes_file_last: true,
        }
    }

    /// Has it read `bytes`, which go along to a file on the Terminal's Environment whose name ends
    /// with `name`, and which Steady deletes with the Terminal. An editor or a pager gets the
    /// file's path as its last argument. A command line of your own says where with `{file}`,
    /// without quotes.
    pub fn with_input_file(mut self, name: impl Into<String>, bytes: Vec<u8>) -> Self {
        if std::mem::take(&mut self.takes_file_last) {
            self.command.push_str(" {file}");
        }
        self.input_file = Some(TerminalInputFile {
            name: name.into(),
            bytes,
        });
        self
    }

    /// What a popup of this is called.
    pub(super) fn title(&self) -> &str {
        &self.title
    }

    /// The request's part of this.
    pub(super) fn open(self, on_exit: TerminalOnExit) -> TerminalOpen {
        TerminalOpen {
            command: Some(self.command),
            input_file: self.input_file,
            on_exit,
            ..TerminalOpen::default()
        }
    }
}

/// `word` as one word of a command line, for a POSIX shell and for fish alike.
fn quoted(word: &str) -> String {
    let mut quoted = String::from("'");
    for character in word.chars() {
        match character {
            // Between quotes, only fish would take it for an escape.
            '\\' => quoted.push_str(r"'\\'"),
            '\'' => quoted.push_str(r"'\''"),
            other => quoted.push(other),
        }
    }
    quoted.push('\'');
    quoted
}

/// The end of `text`, as much as an input file holds, from the start of a line.
fn newest(mut text: String) -> String {
    let over = text.len().saturating_sub(MAX_INPUT_FILE_LEN);
    if over == 0 {
        return text;
    }
    let from = (over..text.len()).find(|at| text.is_char_boundary(*at));
    let from = from.unwrap_or(text.len());
    // The byte before it says whether a line starts there. The last byte starts none, so a line
    // that is too long on its own keeps its end.
    let before = from - 1;
    let end = text.as_bytes()[before..text.len() - 1]
        .iter()
        .position(|it| *it == b'\n');
    text.split_off(end.map_or(from, |end| before + end + 1))
}

impl App {
    /// Opens a one-shot Tab of the open Thread after the open Tab, and goes there once Steady has
    /// opened it. It closes when the program exits.
    pub fn open_one_shot_tab(&mut self, launch: Launch) -> Vec<Effect> {
        let effect = self.one_shot_tab(launch);
        self.after_call(effect.into_iter().collect())
    }

    pub(super) fn one_shot_tab(&mut self, launch: Launch) -> Option<Effect> {
        self.open_after_open_tab(launch.open(TerminalOnExit::Close))
    }

    fn open_after_open_tab(&mut self, open: TerminalOpen) -> Option<Effect> {
        let position = match self.tab_id().cloned() {
            None => NewTabPosition::AfterConversation,
            Some(tab_id) => NewTabPosition::After { tab_id },
        };
        self.open_in_thread(TerminalOpen {
            placement: Some(TerminalOpenPlacement::NewTab { position }),
            ..open
        })
    }

    /// Opens the scrollback and the screen of the focused Terminal in the editor, as plain text in
    /// a one-shot Tab.
    pub(super) fn edit_scrollback(&mut self) -> Option<Effect> {
        let focused = self.focused_terminal().or_else(|| self.focused_in_tab());
        let Some(id) = focused.cloned() else {
            self.inform("No Terminal has the focus".to_owned());
            return None;
        };
        let text = match self.view().pane_state(&id) {
            PaneState::Running(mirror)
            | PaneState::Ended {
                mirror: Some(mirror),
                ..
            } => mirror.text(),
            _ => {
                self.inform("There is nothing to open yet".to_owned());
                return None;
            }
        };
        match text {
            Ok(mut text) => {
                text.push('\n');
                let launch =
                    Launch::editor([]).with_input_file(SCROLLBACK_FILE, newest(text).into_bytes());
                self.one_shot_tab(launch)
            }
            Err(error) => {
                self.fail(error.to_string());
                None
            }
        }
    }

    /// Runs a `[[keys.command]]`, whose key has been pressed. The key of the open popup closes it.
    pub(super) fn run_command(&mut self, command: KeyCommand) -> Vec<Effect> {
        self.close_popup();
        self.page_state.is_searching = false;
        // It covers where the command would go.
        if self.full_screen.is_some() {
            return Vec::new();
        }
        if let Some(effects) = self.command_over_popup(&command.key) {
            return effects;
        }
        let launch = Launch::command(command.command);
        let on_exit = match command.on_exit {
            OnExit::Close => TerminalOnExit::Close,
            OnExit::Keep => TerminalOnExit::Keep,
        };
        match command.run {
            RunIn::Popup => self.popup_with(launch, PopupPlace::Here, on_exit, Some(command.key)),
            RunIn::Tab => {
                let open = launch.open(on_exit);
                self.open_after_open_tab(open).into_iter().collect()
            }
            RunIn::Split => {
                let open = launch.open(on_exit);
                self.split_for(open).into_iter().collect()
            }
        }
    }

    /// Opens this in a new Pane of the open Tab: beside the focused one, or in the conversation's
    /// Tab as its terminal Pane, which doesn't split.
    fn split_for(&mut self, open: TerminalOpen) -> Option<Effect> {
        let placement = match &self.thread {
            Some(thread) if self.tab_id().is_none() => {
                if self.has_conversation_pane(&thread.id) {
                    self.inform(
                        "The conversation's Pane is taken: split from a terminal Tab".to_owned(),
                    );
                    return None;
                }
                Some(TerminalOpenPlacement::ConversationPane)
            }
            Some(_) => {
                let Some(terminal_id) = self.focused_in_tab().cloned() else {
                    self.inform(NEEDS_NEWER.to_owned());
                    return None;
                };
                Some(TerminalOpenPlacement::Split {
                    terminal_id,
                    direction: SplitDirection::Beside,
                })
            }
            // Which `open_in_thread` says.
            None => None,
        };
        self.open_in_thread(TerminalOpen { placement, ..open })
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_INPUT_FILE_LEN, newest};

    #[test]
    fn a_scrollback_that_is_too_long_keeps_its_newest_whole_lines() {
        let fits = "é".repeat(MAX_INPUT_FILE_LEN / 2);
        assert_eq!(newest(fits.clone()), fits);
        let long = format!("old\nolder\n{fits}");
        assert_eq!(newest(long), fits);
        // The cut falls right at the start of a line.
        let rest = "a".repeat(MAX_INPUT_FILE_LEN - 4);
        let long = format!("old\nnew\n{rest}");
        assert_eq!(newest(long), format!("new\n{rest}"));
        // One line that is too long on its own.
        let line = format!("{}\n", "a".repeat(MAX_INPUT_FILE_LEN));
        assert_eq!(newest(line.clone()), line[1..]);
        // The cut falls inside a character, and then inside the first line that is left.
        let long = format!("é\nkept\n{}", "a".repeat(MAX_INPUT_FILE_LEN - 7));
        assert_eq!(
            newest(long),
            format!("kept\n{}", "a".repeat(MAX_INPUT_FILE_LEN - 7))
        );
    }
}
