//! The events of streamed text, which are alike for assistant messages and visible reasoning.

use serde::{Deserialize, Serialize};

use crate::event::{EventKind, MessageId, ReasoningId};

/// Whether streamed text is an assistant message or visible reasoning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BlockKind {
    Text,
    Thinking,
}

impl BlockKind {
    pub(crate) fn started(self, id: &str) -> EventKind {
        match self {
            Self::Text => EventKind::AssistantMessageStarted {
                message_id: MessageId::new(id),
            },
            Self::Thinking => EventKind::ReasoningStarted {
                reasoning_id: ReasoningId::new(id),
            },
        }
    }

    pub(crate) fn delta(self, id: &str, delta: String) -> EventKind {
        match self {
            Self::Text => EventKind::AssistantTextDelta {
                message_id: MessageId::new(id),
                delta,
            },
            Self::Thinking => EventKind::ReasoningDelta {
                reasoning_id: ReasoningId::new(id),
                delta,
            },
        }
    }

    pub(crate) fn finished(self, id: &str) -> EventKind {
        match self {
            Self::Text => EventKind::AssistantMessageFinished {
                message_id: MessageId::new(id),
            },
            Self::Thinking => EventKind::ReasoningFinished {
                reasoning_id: ReasoningId::new(id),
            },
        }
    }
}
