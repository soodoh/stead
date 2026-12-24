//! What pi asks the user as Harness questions, and the answers back.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::wire::{self, Dialog, ToolQuestions, ToolReply};
use crate::event::{EventKind, ToolCallId};
use crate::jsonl;
use crate::request::{
    OptionId, Question, QuestionAnswer, QuestionDefault, QuestionId, QuestionOption, RequestId,
};

const YES: &str = "yes";
const NO: &str = "no";

/// What waits for the user's answer in pi.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum Ask {
    /// A call of the Stead pi extension's question tool.
    Tool(ToolQuestions),
    /// A dialog of any other extension.
    Dialog(Dialog),
}

impl Ask {
    /// Reads what a record asks, or returns `None` if it asks nothing.
    pub(super) fn read(record: &Value) -> Option<Self> {
        let dialog = Dialog::deserialize(record).ok()?;
        if let Dialog::Input {
            title,
            placeholder: Some(asked),
            ..
        } = &dialog
            && title == wire::QUESTIONS_DIALOG
            && let Some(asked) = jsonl::parse(asked.as_bytes())
            && let Ok(asked) = ToolQuestions::deserialize(asked)
        {
            return Some(Self::Tool(asked));
        }
        Some(Self::Dialog(dialog))
    }

    /// How long pi waits for the answer, in milliseconds.
    pub(super) fn timeout(&self) -> Option<u64> {
        match self {
            Self::Tool(_) => None,
            Self::Dialog(dialog) => dialog.timeout(),
        }
    }

    /// The tool call that asks, if pi says so.
    pub(super) fn call_id(&self) -> Option<&ToolCallId> {
        match self {
            Self::Tool(asked) => Some(&asked.call_id),
            Self::Dialog(_) => None,
        }
    }

    /// The event that asks the user.
    pub(super) fn event(&self, id: &str) -> EventKind {
        EventKind::QuestionAsked {
            request_id: RequestId::new(id),
            call_id: self.call_id().cloned(),
            questions: match self {
                Self::Tool(asked) => asked.questions.clone(),
                Self::Dialog(dialog) => vec![dialog.question()],
            },
            blocking: true,
        }
    }

    /// The record that answers it, or `None` if the answers don't fit the dialog.
    pub(super) fn answer(&self, id: &str, answers: &[QuestionAnswer]) -> Option<Value> {
        match self {
            Self::Tool(_) => Some(wire::reply_to_tool(id, &ToolReply::Answered { answers })),
            Self::Dialog(dialog) => dialog.answer(id, answers),
        }
    }

    /// The record that closes it because the user replies with a message.
    pub(super) fn dismiss(&self, id: &str) -> Value {
        match self {
            Self::Tool(_) => wire::reply_to_tool(id, &ToolReply::Dismissed),
            Self::Dialog(_) => wire::cancel_dialog(id),
        }
    }
}

impl Dialog {
    /// How long pi waits for the answer, in milliseconds.
    fn timeout(&self) -> Option<u64> {
        match self {
            Self::Select { timeout, .. }
            | Self::Confirm { timeout, .. }
            | Self::Input { timeout, .. } => *timeout,
            Self::Editor { .. } => None,
        }
        .filter(|timeout| *timeout > 0)
    }

    /// The question that the dialog is.
    fn question(&self) -> Question {
        let option = |id: String, label: &str| QuestionOption {
            id: OptionId::new(id),
            label: label.to_owned(),
            description: None,
            preview: None,
        };
        // A placeholder is only a hint, so it is shown as part of the question.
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
            Self::Editor { title, .. } => (title, None, Vec::new()),
        };
        let text = match details.filter(|details| !details.is_empty()) {
            Some(details) => format!("{title}\n\n{details}"),
            None => title.clone(),
        };
        // A select without options takes nothing at all, so the user can only dismiss it.
        let free_text = matches!(self, Self::Input { .. } | Self::Editor { .. });
        let default = match self {
            Self::Editor {
                prefill: Some(text),
                ..
            } if !text.is_empty() => Some(QuestionDefault::Text { text: text.clone() }),
            _ => None,
        };
        Question {
            id: QuestionId::new("answer"),
            header: None,
            text,
            free_text,
            options,
            multi_select: false,
            // Every dialog wants an option or a text, which can be empty. A user who gives
            // neither dismisses it.
            required: true,
            default,
            min_selected: None,
            max_selected: None,
        }
    }

    /// The record that answers it, or `None` if the answer doesn't fit the dialog.
    fn answer(&self, id: &str, answers: &[QuestionAnswer]) -> Option<Value> {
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
