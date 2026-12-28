//! Public command model sent from Steady to a Harness adapter.
//!
//! Every [`Command`] carries a Steady-assigned [`CommandId`], which flows through to the
//! holder's write request so commands are written to the Harness process exactly once across
//! Steady restarts.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::capabilities::AccessLevel;
use crate::event::{Anchor, BackgroundWorkId, SubagentScope};
use crate::id::string_id;
use crate::model_option::ModelOptionValue;
use crate::request::{OptionId, QuestionAnswer, RequestId};

string_id!(
    /// A Steady-assigned command identifier used to deduplicate writes across restarts.
    CommandId
);

/// An attachment included inside a prompt or user message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Attachment {
    /// A file attachment referenced by path on the Thread's Environment.
    Path {
        /// File path on the Environment.
        path: PathBuf,
        /// Optional MIME media type (for example `"image/png"` or `"application/pdf"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        media_type: Option<String>,
    },
    /// A harness-native content block (such as an inline base64 image or PDF block).
    Native {
        /// Optional MIME media type when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        media_type: Option<String>,
        /// The harness-native JSON block payload.
        block: Value,
    },
}

impl Attachment {
    /// Creates a path attachment with no explicit media type.
    pub fn path(path: impl Into<PathBuf>) -> Self {
        Self::Path {
            path: path.into(),
            media_type: None,
        }
    }

    /// Creates a path attachment with an explicit MIME media type.
    pub fn path_with_media_type(path: impl Into<PathBuf>, media_type: impl Into<String>) -> Self {
        Self::Path {
            path: path.into(),
            media_type: Some(media_type.into()),
        }
    }

    /// Creates a harness-native attachment block with no explicit media type.
    pub fn native(block: Value) -> Self {
        Self::Native {
            media_type: None,
            block,
        }
    }

    /// Creates a harness-native attachment block with an explicit MIME media type.
    pub fn native_with_media_type(media_type: impl Into<String>, block: Value) -> Self {
        Self::Native {
            media_type: Some(media_type.into()),
            block,
        }
    }
}

/// One ordered block of content in a prompt or echoed user message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ContentBlock {
    /// Plain text content.
    Text {
        /// The text payload.
        text: String,
    },
    /// A file or harness-native attachment.
    Attachment {
        /// The attached file or native block.
        attachment: Attachment,
    },
}

impl ContentBlock {
    /// Creates a plain-text content block.
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    /// Wraps an [`Attachment`] as a content block.
    pub fn attachment(attachment: Attachment) -> Self {
        Self::Attachment { attachment }
    }
}

/// A command Steady sends to a Harness adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    /// Steady's unique id for this command.
    pub id: CommandId,
    /// What Steady is asking the Harness to do.
    #[serde(flatten)]
    pub body: CommandBody,
}

impl Command {
    /// Creates a command with the given id and body.
    pub fn new(id: CommandId, body: CommandBody) -> Self {
        Self { id, body }
    }

    /// Creates a [`CommandBody::Prompt`] command with ordered content blocks.
    pub fn prompt(id: CommandId, content: Vec<ContentBlock>) -> Self {
        Self {
            id,
            body: CommandBody::Prompt { content },
        }
    }

    /// Creates a [`CommandBody::Prompt`] command containing a single text block.
    pub fn prompt_text(id: CommandId, text: impl Into<String>) -> Self {
        Self::prompt(id, vec![ContentBlock::text(text)])
    }

    /// Creates a [`CommandBody::Interrupt`] command.
    pub fn interrupt(id: CommandId) -> Self {
        Self {
            id,
            body: CommandBody::Interrupt,
        }
    }
}

/// The action carried by a [`Command`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum CommandBody {
    /// Sends a user prompt to start or continue a Turn.
    Prompt {
        /// Ordered text and attachment blocks.
        content: Vec<ContentBlock>,
    },
    /// Interrupts the currently running Turn.
    Interrupt,
    /// Sends a user message into the running Turn.
    Steer {
        /// Ordered text and attachment blocks.
        content: Vec<ContentBlock>,
    },
    /// Takes back a sent steer, or a prompt sent into a running Turn, that the agent hasn't read.
    ///
    /// Its outcome is a
    /// [`SteerWithdrawalFinished`](crate::event::EventKind::SteerWithdrawalFinished). Until then
    /// the message may still be read.
    WithdrawSteer {
        /// The command that sent the message.
        steer: CommandId,
    },
    /// Answers an [`ApprovalRequested`](crate::event::EventKind::ApprovalRequested).
    AnswerApproval {
        /// The request.
        request_id: RequestId,
        /// The option the user chose.
        option_id: OptionId,
        /// What to tell the Harness along with the answer, such as why it was denied. A Harness
        /// that takes no message doesn't get it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// Answers a [`QuestionAsked`](crate::event::EventKind::QuestionAsked).
    AnswerQuestion {
        /// The request.
        request_id: RequestId,
        /// One answer per question, also to one the user skips. If they don't pass
        /// [`Adapter::check_answers`](crate::adapter::Adapter::check_answers), the question
        /// stays open.
        answers: Vec<QuestionAnswer>,
    },
    /// Closes a [`QuestionAsked`](crate::event::EventKind::QuestionAsked) without an answer,
    /// because the user replies with an ordinary message instead.
    DismissQuestion {
        /// The request.
        request_id: RequestId,
    },
    /// Changes what the Harness may do without asking.
    SetAccessLevel {
        /// The new level.
        level: AccessLevel,
    },
    /// Turns plan mode on or off.
    SetPlanMode {
        /// Whether plan mode should be on.
        enabled: bool,
    },
    /// Switches the model.
    SetModel {
        /// The Harness's name for the model.
        model: String,
    },
    /// Changes how much effort the model makes.
    SetEffort {
        /// The Harness's name for the effort level.
        effort: String,
    },
    /// Sets one of the options of the model.
    ///
    /// It can come before the session has said which options its model offers, so an adapter
    /// takes the value through [`ModelOption::accept`](crate::model_option::ModelOption::accept)
    /// once it knows the option.
    SetModelOption {
        /// The [id](crate::model_option::ModelOption::id) of the option.
        option: String,
        /// The new value.
        value: ModelOptionValue,
    },
    /// Compacts the model's context.
    Compact {
        /// What the summary should focus on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
    },
    /// Renames the Harness session.
    Rename {
        /// The new title.
        title: String,
    },
    /// Starts a Fresh session, which the Harness reports as a
    /// [`SessionSwitched`](crate::event::EventKind::SessionSwitched).
    FreshSession,
    /// Stops one Subagent.
    StopSubagent {
        /// The scope that its events carry.
        subagent: SubagentScope,
    },
    /// Moves a Subagent to the background, so that the Turn goes on without waiting for it.
    BackgroundSubagent {
        /// The scope that its events carry.
        subagent: SubagentScope,
    },
    /// Stops one entry of the Background work, as last
    /// [reported](crate::event::EventKind::BackgroundWorkChanged). The Harness may start a Turn
    /// because of it.
    StopBackgroundWork {
        /// The entry.
        work: BackgroundWorkId,
    },
    /// Sends a message to a running Subagent.
    SteerSubagent {
        /// The scope that its events carry.
        subagent: SubagentScope,
        /// Ordered text and attachment blocks.
        content: Vec<ContentBlock>,
    },
    /// Rewinds the Harness session so that the item at the anchor is the last one it keeps.
    RewindTo {
        /// The last item to keep.
        anchor: Anchor,
    },
}
