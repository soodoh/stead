//! The Needs you page's content, as an outline page: what waits on the user, by kind.

use ratatui::style::Stylize;

use super::ViewState;
use super::outline::{Group, Hint, Outline, Row};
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

/// What the fold of the group of `kind` is kept under.
fn group_name(kind: &str) -> String {
    format!("needs_you.{kind}")
}

impl ViewState<'_> {
    /// The Needs you page as it is now.
    pub(crate) fn needs_you(&self) -> Outline {
        let hint = |action, label: &str| {
            let key = self.loaded.keymap.key_for(Context::Page, action)?;
            Some(Hint {
                key,
                label: label.to_owned(),
            })
        };
        let groups = GROUPS.into_iter().filter_map(|(kind, title)| {
            let is_known = |kind: &str| GROUPS.iter().any(|(it, _)| *it == kind);
            let records = self.index.needs_you().into_iter();
            let rows: Vec<Row> = records
                .filter(|(_, it)| it.kind == kind || (kind == "other" && !is_known(&it.kind)))
                .map(|(id, record)| {
                    let has_thread = record.thread_id.is_some();
                    let open = has_thread.then(|| hint(Action::Open, "open its Thread"));
                    Row {
                        id: id.to_owned(),
                        mark: "◆".magenta(),
                        title: record.title.clone(),
                        right: age(record.created_at, self.now),
                        detail: record
                            .summary
                            .as_deref()
                            .map(one_line)
                            .into_iter()
                            .collect(),
                        hints: open.flatten().into_iter().collect(),
                    }
                })
                .collect();
            let name = group_name(kind);
            (!rows.is_empty()).then(|| Group {
                folded: self.folds.get(&name).copied().unwrap_or(false),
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
