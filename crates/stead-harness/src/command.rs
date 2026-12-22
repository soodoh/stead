//! Public M1 command model sent from Steady to a Harness adapter.
//!
//! Every [`Command`] carries a Steady-assigned [`CommandId`], which flows through to the
//! holder's write request so commands are written to the Harness process exactly once across
//! Steady restarts.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::id::string_id;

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

    /// Creates a path-attachment content block with an optional MIME media type.
    pub fn path_attachment(path: impl Into<PathBuf>, media_type: Option<&str>) -> Self {
        Self::Attachment {
            attachment: Attachment::Path {
                path: path.into(),
                media_type: media_type.map(str::to_owned),
            },
        }
    }

    /// Creates a native-attachment content block with an optional MIME media type.
    pub fn native_attachment(block: Value, media_type: Option<&str>) -> Self {
        Self::Attachment {
            attachment: Attachment::Native {
                media_type: media_type.map(str::to_owned),
                block,
            },
        }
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
}
