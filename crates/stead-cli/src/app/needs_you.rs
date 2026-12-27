//! The Needs you page's content, as an outline page: what waits on the user, by kind.

use ratatui::style::Stylize;
use stead_protocol::Timestamp;
use stead_protocol::terminal::TerminalOnExit;
use stead_protocol::thread_log::ItemId;

use super::index::NeedsYouRecord;
use super::outline::{Group, Outline, Row};
use super::{App, Effect, Focus, Launch, PopupPlace, ViewState};
use crate::config::View;
use crate::keymap::{Action, Context};
use crate::render::age;
use crate::text::one_line;

/// The kinds of record, in the order their groups show. The last one takes the kinds that this
/// `stead` doesn't know.
const GROUPS: [(&str, &str); 4] = [
    ("approval", "Approvals"),
    ("question", "Questions"),
    ("settings_error", "Settings errors"),
    ("other", "Other"),
];

/// The file of the settings error that `record` is, if it is one and says which.
fn broken_file(record: &NeedsYouRecord) -> Option<&str> {
    record
        .file
        .as_deref()
        .filter(|_| record.kind == "settings_error")
}

/// What the fold of the group of `kind` is kept under.
fn group_name(kind: &str) -> String {
    format!("needs_you.{kind}")
}

impl ViewState<'_> {
    /// The right side of a record's line: the Environment it is of, and how long it has waited.
    fn chip_and_age(&self, created_at: Option<Timestamp>) -> String {
        let environment = self.environment.to_string();
        match age(created_at, self.now) {
            age if age.is_empty() => environment,
            age => format!("{environment} · {age}"),
        }
    }

    /// The Needs you page as it is now.
    pub(crate) fn needs_you(&self) -> Outline {
        let hint = |action, label| self.hint(Context::Page, action, label);
        let groups = GROUPS.into_iter().filter_map(|(kind, title)| {
            let is_known = |kind: &str| GROUPS.iter().any(|(it, _)| *it == kind);
            let records = self.index.needs_you().into_iter();
            let rows: Vec<Row> = records
                .filter(|(_, it)| it.kind == kind || (kind == "other" && !is_known(&it.kind)))
                .map(|(id, record)| {
                    let file = broken_file(record);
                    let open = if record.thread_id.is_some() {
                        hint(Action::Open, "open its Thread")
                    } else if record.kind == "settings_error" {
                        hint(Action::Open, "open Settings")
                    } else {
                        None
                    };
                    let edit = file.and_then(|_| hint(Action::EditInEditor, "edit the file"));
                    let summary = record.summary.as_deref().map(one_line);
                    Row {
                        id: id.to_owned(),
                        mark: "◆".magenta(),
                        title: record.title.clone(),
                        right: self.chip_and_age(record.created_at),
                        detail: file.map(one_line).into_iter().chain(summary).collect(),
                        hints: open.into_iter().chain(edit).collect(),
                        ..Row::default()
                    }
                })
                .collect();
            let name = group_name(kind);
            (!rows.is_empty()).then(|| Group {
                folded: self.is_folded(&name, false),
                name,
                title: title.to_owned(),
                rows,
            })
        });
        Outline {
            groups: groups.collect(),
            empty: "Nothing needs you.".to_owned(),
            fold_hints: hint(Action::Fold, "fold or unfold").into_iter().collect(),
            ..Outline::default()
        }
    }
}

impl App {
    /// Opens what the record with this key is about: the Thread of an approval or a question,
    /// with the request focused, or the Settings View of a settings error. It answers nothing.
    pub(super) fn open_needs_you(&mut self, id: &str) -> Vec<Effect> {
        let Some(record) = self.index.needs_you_record(id) else {
            return Vec::new();
        };
        let Some(thread_id) = record.thread_id.clone() else {
            if record.kind == "settings_error" {
                return self.show(View::Settings);
            }
            return Vec::new();
        };
        let is_request = matches!(record.kind.as_str(), "approval" | "question");
        let effects = self.open_thread_anywhere(&thread_id);
        let open = self.thread.as_mut().filter(|open| open.id == thread_id);
        if let Some(open) = open.filter(|_| is_request) {
            // Steady keeps the record under the id of the request's item.
            open.sought_request = Some(ItemId::new(id));
            self.set_focus(Focus::Conversation);
        }
        effects
    }

    /// Opens the selected settings error's file in `$EDITOR`, at its line, in a popup on its
    /// Environment.
    pub(super) fn edit_selected_file(&mut self) -> Vec<Effect> {
        if self.view != Some(View::NeedsYou) || self.focus != Focus::Page {
            return Vec::new();
        }
        let page = self.view().needs_you();
        let row = page.selected_row(self.page_state.selection.as_ref());
        let record = row.and_then(|row| self.index.needs_you_record(&row.id));
        let Some((file, line)) =
            record.and_then(|record| Some((broken_file(record)?, record.line)))
        else {
            return Vec::new();
        };
        let line = line.map(|line| format!("+{line}"));
        let launch = Launch::editor(line.as_deref().into_iter().chain([file]));
        let place = PopupPlace::Directory {
            environment: self.environment.clone(),
            cwd: None,
        };
        self.popup_with(launch, place, TerminalOnExit::Close, None)
    }
}
