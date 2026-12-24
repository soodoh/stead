//! What a Harness asks the user, and what the user can answer: approvals and questions.
//!
//! An [`EventKind::ApprovalRequested`] or [`EventKind::QuestionAsked`] opens a request. A
//! [`CommandBody::AnswerApproval`], [`CommandBody::AnswerQuestion`] or
//! [`CommandBody::DismissQuestion`] with the same [`RequestId`] answers it, unless an
//! [`EventKind::RequestWithdrawn`] comes first.
//!
//! [`EventKind::ApprovalRequested`]: crate::event::EventKind::ApprovalRequested
//! [`EventKind::QuestionAsked`]: crate::event::EventKind::QuestionAsked
//! [`EventKind::RequestWithdrawn`]: crate::event::EventKind::RequestWithdrawn
//! [`CommandBody::AnswerApproval`]: crate::command::CommandBody::AnswerApproval
//! [`CommandBody::AnswerQuestion`]: crate::command::CommandBody::AnswerQuestion
//! [`CommandBody::DismissQuestion`]: crate::command::CommandBody::DismissQuestion

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::id::string_id;

string_id!(
    /// Identifies one approval request or question.
    ///
    /// It stays the same across a Steady restart, so Steady can ask the user again and still
    /// answer the original request. An adapter must therefore take it from the Harness or keep
    /// it in its saved state, and never reuse one within a Harness session.
    RequestId
);

string_id!(
    /// Identifies one question within its request.
    QuestionId
);

string_id!(
    /// Identifies one of the options of an approval request or a question.
    OptionId
);

/// One way to answer an approval request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalOption {
    /// The id to answer with, unique within the request.
    pub id: OptionId,
    /// What choosing it does.
    pub kind: ApprovalOptionKind,
    /// Short text to show for it.
    pub label: String,
}

/// What choosing an [`ApprovalOption`] does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ApprovalOptionKind {
    /// Allows this one action.
    AllowOnce,
    /// Allows this action and later ones like it, as far as the Harness defines that.
    AllowAlways,
    /// Denies this one action.
    DenyOnce,
    /// Denies this action and later ones like it, as far as the Harness defines that.
    DenyAlways,
}

/// One question of a [`EventKind::QuestionAsked`](crate::event::EventKind::QuestionAsked).
///
/// A question without options can only be answered with text. The user may skip any question
/// that isn't [`required`](Self::required).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    /// The id to answer with, unique within the request.
    pub id: QuestionId,
    /// A few words that name the question, when the Harness gives them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    /// The question itself.
    pub text: String,
    /// The answers the Harness offers, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<QuestionOption>,
    /// Whether more than one option can be selected.
    #[serde(default)]
    pub multi_select: bool,
    /// Whether the user can answer with text of their own, instead of an option or beside it.
    #[serde(default)]
    pub free_text: bool,
    /// Whether the question can't be skipped.
    #[serde(default)]
    pub required: bool,
    /// The answer to start from, when the Harness gives one. It only counts once the user
    /// sends it: a skipped question has no answer, whatever its default is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<QuestionDefault>,
    /// The fewest options an answer that selects any can have, if there is a limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_selected: Option<u32>,
    /// The most options an answer can have, if there is a limit. Without
    /// [`multi_select`](Self::multi_select) it is 1 in any case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_selected: Option<u32>,
}

/// One answer that a [`Question`] offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    /// The id to answer with, unique within the question.
    pub id: OptionId,
    /// Short text to show for it.
    pub label: String,
    /// What choosing it means, when the Harness explains it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// What choosing it would give, such as a mockup or some code, as Markdown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

/// The answer that a [`Question`] starts from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum QuestionDefault {
    /// Text to start from.
    Text {
        /// The text.
        text: String,
    },
    /// Options that start out selected.
    Options {
        /// The options.
        selected: Vec<OptionId>,
    },
}

/// The user's answer to one [`Question`]. One that selects nothing and has no text skips the
/// question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    /// The question this answers.
    pub question_id: QuestionId,
    /// The options the user selected.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected: Vec<OptionId>,
    /// The user's own text, where [`Question::free_text`] allows it. The check takes an empty
    /// text for an answer, because clearing what a dialog starts with is one. A Harness that
    /// has no use for blank text may take it for a skipped question, as Claude does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Checks that `answers` has exactly one answer to each of `questions`, in any order, and that
/// each one fits its question.
///
/// This is what every Harness has in common. To check an answer to an open question, use
/// [`Adapter::check_answers`](crate::adapter::Adapter::check_answers), which also asks the
/// adapter.
pub fn check_answers(
    questions: &[Question],
    answers: &[QuestionAnswer],
) -> Result<(), AnswerError> {
    for (index, answer) in answers.iter().enumerate() {
        let question_id = &answer.question_id;
        let Some(question) = questions.iter().find(|asked| asked.id == *question_id) else {
            return Err(AnswerError::UnknownQuestion {
                question_id: question_id.clone(),
            });
        };
        let mut earlier = answers[..index].iter();
        if earlier.any(|earlier| earlier.question_id == *question_id) {
            return Err(AnswerError::RepeatedAnswer {
                question_id: question_id.clone(),
            });
        }
        question.check(answer)?;
    }
    let is_answered = |question: &&Question| answers.iter().any(|a| a.question_id == question.id);
    match questions.iter().find(|question| !is_answered(question)) {
        Some(question) => Err(AnswerError::MissingAnswer {
            question_id: question.id.clone(),
        }),
        None => Ok(()),
    }
}

impl Question {
    /// Checks that an answer to this question fits it.
    fn check(&self, answer: &QuestionAnswer) -> Result<(), AnswerError> {
        let question_id = self.id.clone();
        for (index, selected) in answer.selected.iter().enumerate() {
            let option_id = selected.clone();
            if !self.options.iter().any(|option| option.id == option_id) {
                return Err(AnswerError::UnknownOption {
                    question_id,
                    option_id,
                });
            }
            if answer.selected[..index].contains(selected) {
                return Err(AnswerError::RepeatedOption {
                    question_id,
                    option_id,
                });
            }
        }
        if answer.text.is_some() && !self.free_text {
            return Err(AnswerError::FreeTextNotAllowed { question_id });
        }
        if answer.selected.is_empty() {
            // Text takes the place of the options, so their limits don't apply.
            return if self.required && answer.text.is_none() {
                Err(AnswerError::Required { question_id })
            } else {
                Ok(())
            };
        }
        let count = u32::try_from(answer.selected.len()).unwrap_or(u32::MAX);
        let max = if self.multi_select {
            self.max_selected
        } else {
            Some(1)
        };
        if let Some(max) = max.filter(|max| count > *max) {
            return Err(AnswerError::TooManySelected { question_id, max });
        }
        if let Some(min) = self.min_selected.filter(|min| count < *min) {
            return Err(AnswerError::TooFewSelected { question_id, min });
        }
        Ok(())
    }
}

/// Why an answer to a question was refused. The question stays open.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AnswerError {
    /// The Harness has no open question with that request id.
    NotOpen,
    /// An answer is to a question that the request doesn't have.
    UnknownQuestion {
        /// The unknown id.
        question_id: QuestionId,
    },
    /// Two answers are to the same question.
    RepeatedAnswer {
        /// The question.
        question_id: QuestionId,
    },
    /// A question has no answer at all, not even one that skips it.
    MissingAnswer {
        /// The question.
        question_id: QuestionId,
    },
    /// An answer skips a question that is [`required`](Question::required).
    Required {
        /// The question.
        question_id: QuestionId,
    },
    /// An answer selects an option that its question doesn't have.
    UnknownOption {
        /// The question.
        question_id: QuestionId,
        /// The unknown id.
        option_id: OptionId,
    },
    /// An answer selects the same option twice.
    RepeatedOption {
        /// The question.
        question_id: QuestionId,
        /// The option.
        option_id: OptionId,
    },
    /// An answer selects fewer options than its question asks for.
    TooFewSelected {
        /// The question.
        question_id: QuestionId,
        /// The fewest it takes.
        min: u32,
    },
    /// An answer selects more options than its question allows.
    TooManySelected {
        /// The question.
        question_id: QuestionId,
        /// The most it takes.
        max: u32,
    },
    /// An answer has text, but its question only takes the options it offers.
    FreeTextNotAllowed {
        /// The question.
        question_id: QuestionId,
    },
    /// The adapter refused an answer by a rule of its Harness, such as text that isn't a number.
    Refused {
        /// The question.
        question_id: QuestionId,
        /// What is wrong with the answer, for the user to read.
        reason: String,
    },
}

impl fmt::Display for AnswerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotOpen => f.write_str("no question with that request id is open"),
            Self::UnknownQuestion { question_id } => {
                write!(f, "the request has no question \"{question_id}\"")
            }
            Self::RepeatedAnswer { question_id } => {
                write!(f, "question \"{question_id}\" has more than one answer")
            }
            Self::MissingAnswer { question_id } => {
                write!(f, "question \"{question_id}\" has no answer")
            }
            Self::Required { question_id } => {
                write!(f, "question \"{question_id}\" can't be skipped")
            }
            Self::UnknownOption {
                question_id,
                option_id,
            } => write!(
                f,
                "question \"{question_id}\" has no option \"{option_id}\""
            ),
            Self::RepeatedOption {
                question_id,
                option_id,
            } => write!(
                f,
                "the answer to question \"{question_id}\" selects option \"{option_id}\" twice"
            ),
            Self::TooFewSelected { question_id, min } => {
                write!(
                    f,
                    "the answer to question \"{question_id}\" selects fewer than {min}"
                )
            }
            Self::TooManySelected { question_id, max } => {
                write!(
                    f,
                    "the answer to question \"{question_id}\" selects more than {max}"
                )
            }
            Self::FreeTextNotAllowed { question_id } => write!(
                f,
                "question \"{question_id}\" only takes the options it offers"
            ),
            Self::Refused {
                question_id,
                reason,
            } => write!(
                f,
                "the answer to question \"{question_id}\" is refused: {reason}"
            ),
        }
    }
}

impl std::error::Error for AnswerError {}
