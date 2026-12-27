//! What opens over the shell: the help, the Thread and Project pickers, the Command Palette, a
//! page's filters, a Tab's new name, the question before a Pane or a Tab closes, and what settings are
//! edited in. A popup takes every key but the global layer's, and a click outside it closes it.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use stead_protocol::layout::{LayoutOp, TabId};
use stead_protocol::terminal::TerminalId;
use stead_protocol::thread_log::ThreadId;

use super::outline::Move;
use super::pages::{self, route::PageRoute};
use super::{App, Effect, Form, Sidebar, ViewState};
use crate::config::ProjectKey;
use crate::keymap::{Action, Context, Pending, Resolution};
use crate::render;
use crate::text::one_line;

/// How many rows PageUp and PageDown move in a popup.
const PAGE: usize = 10;

/// The open popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Popup {
    /// The keys that work in `of`, scrolled down by `scroll` lines.
    Help { of: Context, scroll: usize },
    /// A list to choose from, which typing filters.
    Picker {
        kind: PickerKind,
        query: String,
        /// The row the user moved to, or else the first one is selected.
        selected: Option<Choice>,
    },
    /// The open page's filters, with the option at this place selected.
    Filters { at: usize },
    /// Whether to close the Pane of this Terminal, in which a program runs.
    ClosePane(TerminalId),
    /// The new name of this Tab, as far as it is typed.
    RenameTab { tab: TabId, name: String },
    /// Whether to close this Tab, in which a program runs.
    CloseTab(TabId),
    /// The form that a setting is edited in.
    Form(Box<Form>),
    /// The settings of the conversation, over it.
    ConversationSettings,
}

/// What a picker lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PickerKind {
    Threads,
    Projects,
    /// What the Command Palette can do. Threads and the other commands are #240's.
    Commands,
}

/// A row of a picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Choice {
    Thread(ThreadId),
    /// The Project with this id.
    Project(String),
    /// A page, or a tab of it.
    Page(PageRoute),
}

/// How well `name` answers `query`, where less is better: it has the query in one piece, or else
/// its letters in order.
fn rank(name: &str, query: &str) -> Option<u8> {
    let name = one_line(name).to_lowercase();
    let query = query.to_lowercase();
    if name.contains(&query) {
        return Some(0);
    }
    let mut letters = name.chars();
    let is_in_order = query.chars().all(|wanted| letters.any(|it| it == wanted));
    is_in_order.then_some(1)
}

/// The choices that answer `query`, best first and otherwise in the order they had.
fn matching(choices: Vec<(Choice, String)>, query: &str) -> Vec<Choice> {
    let mut ranked: Vec<_> = choices
        .into_iter()
        .filter_map(|(choice, name)| Some((rank(&name, query)?, choice)))
        .collect();
    ranked.sort_by_key(|(rank, _)| *rank);
    ranked.into_iter().map(|(_, choice)| choice).collect()
}

impl ViewState<'_> {
    /// The rows of a picker with this query.
    pub(crate) fn choices(&self, kind: PickerKind, query: &str) -> Vec<Choice> {
        let choices = match kind {
            // The sidebar's order. Archived Threads show once something is typed.
            PickerKind::Threads => {
                let sidebar = Sidebar::new(
                    self.index,
                    self.project,
                    &self.loaded.config.sidebar,
                    false,
                    |_, _| false,
                );
                let rows = sidebar.rows.iter();
                rows.filter(|row| !(query.is_empty() && row.is_archived()))
                    .filter_map(|row| {
                        let id = row.thread()?;
                        let name = self.index.thread(id)?.name().to_owned();
                        Some((Choice::Thread(id.clone()), name))
                    })
                    .collect()
            }
            PickerKind::Projects => self
                .index
                .projects()
                .into_iter()
                .map(|id| {
                    let name = self.index.project_name(&id);
                    (Choice::Project(id), name)
                })
                .collect(),
            PickerKind::Commands => PageRoute::all()
                .into_iter()
                .map(|route| {
                    let name = route.title();
                    (Choice::Page(route), name)
                })
                .collect(),
        };
        matching(choices, query)
    }

    /// The row that is selected of `choices`: the one the user moved to, or else the first.
    pub(crate) fn chosen(choices: &[Choice], selected: Option<&Choice>) -> usize {
        let at = choices.iter().position(|it| Some(it) == selected);
        at.unwrap_or(0)
    }
}

impl App {
    /// Opens a picker, with what is open now selected.
    pub(super) fn open_picker(&mut self, kind: PickerKind) {
        let selected = match kind {
            PickerKind::Threads => self.view().open_thread().cloned().map(Choice::Thread),
            PickerKind::Projects => match &self.project {
                Some(ProjectKey::One { project_id, .. }) => {
                    Some(Choice::Project(project_id.clone()))
                }
                _ => None,
            },
            PickerKind::Commands => None,
        };
        self.open_popup(Popup::Picker {
            kind,
            query: String::new(),
            selected,
        });
    }

    /// Opens the help for what has the focus, or closes it.
    pub(super) fn toggle_help(&mut self) {
        if matches!(self.popup, Some(Popup::Help { .. })) {
            return self.close_popup();
        }
        let of = self.context();
        self.open_popup(Popup::Help { of, scroll: 0 });
    }

    pub(super) fn open_popup(&mut self, popup: Popup) {
        self.popup = Some(popup);
        self.page_state.is_searching = false;
        self.pending = Default::default();
    }

    pub(super) fn close_popup(&mut self) {
        self.popup = None;
        self.pending = Default::default();
    }

    /// Carries out an action while a popup is open. The popup's own act on it, and any other
    /// closes it first.
    pub(super) fn popup_action(&mut self, action: Action) -> Vec<Effect> {
        match action {
            Action::SelectNext => self.move_in_popup(1),
            Action::SelectPrevious => self.move_in_popup(-1),
            Action::Open => return self.choose_selected(),
            Action::Close => self.leave_popup(),
            Action::Help => self.toggle_help(),
            action => {
                self.close_popup();
                return self.act(action, None);
            }
        }
        Vec::new()
    }

    /// Takes a key that isn't bound while a popup is open.
    pub(super) fn popup_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let control = key.modifiers == KeyModifiers::CONTROL;
        let typed = match key.code {
            KeyCode::Char(typed)
                if matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) =>
            {
                Some(typed)
            }
            _ => None,
        };
        match &mut self.popup {
            Some(Popup::Help { .. }) => match (key.code, typed) {
                (KeyCode::PageDown, _) => self.move_in_popup(PAGE as isize),
                (KeyCode::PageUp, _) => self.move_in_popup(-(PAGE as isize)),
                (_, Some('j')) => self.move_in_popup(1),
                (_, Some('k')) => self.move_in_popup(-1),
                // Any other key has read enough.
                _ => self.close_popup(),
            },
            Some(Popup::Picker {
                query, selected, ..
            }) => match (key.code, typed) {
                (KeyCode::Char('c'), _) if control => self.close_popup(),
                (KeyCode::PageDown, _) => self.move_in_popup(PAGE as isize),
                (KeyCode::PageUp, _) => self.move_in_popup(-(PAGE as isize)),
                (KeyCode::Backspace, _) => {
                    query.pop();
                    *selected = None;
                }
                (_, Some(typed)) => {
                    query.push(typed);
                    *selected = None;
                }
                _ => {}
            },
            Some(Popup::Filters { at }) => match (key.code, typed) {
                (KeyCode::Char('c'), _) if control => self.close_popup(),
                (_, Some('j')) => self.move_in_popup(1),
                (_, Some('k')) => self.move_in_popup(-1),
                (_, Some(' ')) => {
                    let at = *at;
                    return self.toggle_filter(at).into_iter().collect();
                }
                _ => {}
            },
            Some(Popup::ClosePane(_) | Popup::CloseTab(_)) => match (key.code, typed) {
                (KeyCode::Char('c'), _) if control => self.close_popup(),
                (_, Some('y' | 'Y')) => return self.confirm_close(),
                (_, Some('n' | 'N')) => self.close_popup(),
                _ => {}
            },
            Some(Popup::Form(_)) if control && key.code == KeyCode::Char('c') => self.leave_popup(),
            Some(Popup::Form(form)) => form.key(key),
            Some(Popup::ConversationSettings) => {
                if control && key.code == KeyCode::Char('c') {
                    self.close_popup();
                    return Vec::new();
                }
                // The keys of the Settings View work here too, as far as there is use for them.
                let keymap = &self.loaded.keymap;
                match keymap.resolve(&mut Pending::default(), Context::Settings, key) {
                    Resolution::Action(Action::SelectNext) => self.move_in_popup(1),
                    Resolution::Action(Action::SelectPrevious) => self.move_in_popup(-1),
                    Resolution::Action(Action::ClearSetting) => return self.clear_setting(),
                    _ => {}
                }
            }
            Some(Popup::RenameTab { name, .. }) => match (key.code, typed) {
                (KeyCode::Char('c'), _) if control => self.close_popup(),
                (KeyCode::Char('u'), _) if control => name.clear(),
                (KeyCode::Backspace, _) => {
                    name.pop();
                }
                (_, Some(typed)) => name.push(typed),
                _ => {}
            },
            None => {}
        }
        Vec::new()
    }

    /// Closes the Pane or the Tab that the popup asks about.
    fn confirm_close(&mut self) -> Vec<Effect> {
        let popup = self.popup.take();
        self.close_popup();
        match popup {
            Some(Popup::ClosePane(terminal)) => self.close_terminal(terminal).into_iter().collect(),
            Some(Popup::CloseTab(tab)) => self.close_terminals_of(&tab),
            _ => Vec::new(),
        }
    }

    /// Gives the Tab the name that was typed, or takes its name away if nothing was.
    fn confirm_name(&mut self) -> Vec<Effect> {
        let Some(Popup::RenameTab { tab, name }) = self.popup.take() else {
            return Vec::new();
        };
        self.close_popup();
        let name = Some(name.trim().to_owned()).filter(|name| !name.is_empty());
        let rename = LayoutOp::RenameTab { tab, name };
        self.edit_layout(rename).into_iter().collect()
    }

    /// Adds pasted text to a picker's query.
    pub(super) fn paste_in_popup(&mut self, text: &str) {
        match &mut self.popup {
            Some(Popup::Picker {
                query, selected, ..
            }) => {
                query.push_str(one_line(text).trim());
                *selected = None;
            }
            Some(Popup::RenameTab { name, .. }) => name.push_str(one_line(text).trim()),
            Some(Popup::Form(form)) => form.paste(text),
            _ => {}
        }
    }

    /// Moves a popup's selection or a form's cursor, or scrolls the help, by this many lines.
    pub(super) fn move_in_popup(&mut self, by: isize) {
        let moved = |at: usize, last: usize| at.saturating_add_signed(by).min(last);
        match &self.popup {
            Some(Popup::Help { of, scroll }) => {
                let last = render::help_max_scroll(&self.view(), self.size, *of);
                let (of, scroll) = (*of, moved((*scroll).min(last), last));
                self.popup = Some(Popup::Help { of, scroll });
            }
            Some(Popup::Picker {
                kind,
                query,
                selected,
            }) => {
                let mut choices = self.view().choices(*kind, query);
                let at = ViewState::chosen(&choices, selected.as_ref());
                let to = moved(at, choices.len().saturating_sub(1));
                let now = (to < choices.len()).then(|| choices.swap_remove(to));
                if let Some(Popup::Picker { selected, .. }) = &mut self.popup {
                    *selected = now;
                }
            }
            Some(Popup::Filters { at }) => {
                let (offered, _) = self.view().offered_filters();
                let last = pages::filter_options(&offered).count().saturating_sub(1);
                let at = moved(*at, last);
                self.popup = Some(Popup::Filters { at });
            }
            Some(Popup::Form(_)) => {
                if let Some(Popup::Form(form)) = &mut self.popup {
                    form.move_by(by);
                }
            }
            Some(Popup::ConversationSettings) => {
                self.move_over_conversation(if by < 0 { Move::Previous } else { Move::Next });
            }
            Some(Popup::ClosePane(_) | Popup::RenameTab { .. } | Popup::CloseTab(_)) | None => {}
        }
    }

    /// Opens the selected row of a picker or a setting, toggles the selected filter, saves a form
    /// or a name, or says yes to a question. The help has none of them, so Enter closes it.
    fn choose_selected(&mut self) -> Vec<Effect> {
        if let Some(Popup::ClosePane(_) | Popup::CloseTab(_)) = self.popup {
            return self.confirm_close();
        }
        if let Some(Popup::RenameTab { .. }) = self.popup {
            return self.confirm_name();
        }
        if let Some(Popup::Form(_)) = self.popup {
            return self.save_form();
        }
        if let Some(Popup::ConversationSettings) = self.popup {
            return self.open_over_conversation();
        }
        if let Some(Popup::Filters { at }) = self.popup {
            return self.toggle_filter(at).into_iter().collect();
        }
        let Some(Popup::Picker {
            kind,
            query,
            selected,
        }) = &self.popup
        else {
            self.close_popup();
            return Vec::new();
        };
        let mut choices = self.view().choices(*kind, query);
        let at = ViewState::chosen(&choices, selected.as_ref());
        // With nothing that matches, the picker stays for another query.
        if at >= choices.len() {
            return Vec::new();
        }
        let choice = choices.swap_remove(at);
        self.choose(choice)
    }

    /// Closes the picker and opens what was chosen in it.
    pub(super) fn choose(&mut self, choice: Choice) -> Vec<Effect> {
        self.close_popup();
        match choice {
            Choice::Thread(id) => self.open_thread_anywhere(&id),
            Choice::Project(id) => self.switch_project(&id),
            Choice::Page(route) => self.open_page(route),
        }
    }
}
