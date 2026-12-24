//! pi's dialogs as Harness questions, and the answers back.

use serde_json::{Value, json};

use super::wire::Dialog;
use crate::event::EventKind;
use crate::request::{OptionId, Question, QuestionAnswer, QuestionId, QuestionOption, RequestId};

const YES: &str = "yes";
const NO: &str = "no";

impl Dialog {
    /// How long pi waits for the answer, in milliseconds.
    pub(super) fn timeout(&self) -> Option<u64> {
        match self {
            Self::Select { timeout, .. }
            | Self::Confirm { timeout, .. }
            | Self::Input { timeout, .. } => *timeout,
            Self::Editor { .. } => None,
        }
        .filter(|timeout| *timeout > 0)
    }

    /// The event that asks the user.
    pub(super) fn question(&self, id: &str) -> EventKind {
        let option = |id: String, label: &str| QuestionOption {
            id: OptionId::new(id),
            label: label.to_owned(),
            description: None,
            preview: None,
        };
        // What the user starts from is shown as part of the question. A placeholder is only a
        // hint, and a prefill doesn't use `default` yet.
        let (title, details, options) = match self {
            Self::Select { title, options, .. } => {
                let options = options.iter().enumerate();
                let options = options.map(|(index, label)| option(index.to_string(), label));
                (title, None, options.collect())
            }
            Self::Confirm { title, message, .. } => {
                let options = vec![option(YES.into(), "Yes"), option(NO.into(), "No")];
                (title, message.as_deref(), options)
            }
            Self::Input {
                title, placeholder, ..
            } => (title, placeholder.as_deref(), Vec::new()),
            Self::Editor { title, prefill } => (title, prefill.as_deref(), Vec::new()),
        };
        let text = match details.filter(|details| !details.is_empty()) {
            Some(details) => format!("{title}\n\n{details}"),
            None => title.clone(),
        };
        // A select without options takes nothing at all, so the user can only dismiss it.
        let free_text = matches!(self, Self::Input { .. } | Self::Editor { .. });
        EventKind::QuestionAsked {
            request_id: RequestId::new(id),
            call_id: None,
            questions: vec![Question {
                id: QuestionId::new("answer"),
                header: None,
                text,
                free_text,
                options,
                multi_select: false,
                // Every dialog wants an option or a text, which can be empty. A user who gives
                // neither dismisses it.
                required: true,
                default: None,
                min_selected: None,
                max_selected: None,
            }],
            blocking: true,
        }
    }

    /// The record that answers it, or `None` if the answer doesn't fit the dialog.
    pub(super) fn answer(&self, id: &str, answers: &[QuestionAnswer]) -> Option<Value> {
        let [answer] = answers else {
            return None;
        };
        let selected = answer.selected.first().map(OptionId::as_str);
        let (field, value) = match self {
            Self::Select { options, .. } => {
                let index: usize = selected?.parse().ok()?;
                ("value", json!(options.get(index)?))
            }
            Self::Confirm { .. } => match selected? {
                YES => ("confirmed", json!(true)),
                NO => ("confirmed", json!(false)),
                _ => return None,
            },
            Self::Input { .. } | Self::Editor { .. } => ("value", json!(answer.text.as_ref()?)),
        };
        Some(json!({"type": "extension_ui_response", "id": id, field: value}))
    }
}
