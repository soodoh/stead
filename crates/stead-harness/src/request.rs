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
/// A question without options can only be answered with text.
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
    /// Whether the user can answer with text of their own.
    #[serde(default)]
    pub free_text: bool,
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
}

/// The user's answer to one [`Question`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    /// The question this answers.
    pub question_id: QuestionId,
    /// The options the user selected.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected: Vec<OptionId>,
    /// The user's own text, where [`Question::free_text`] allows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}
