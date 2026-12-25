//! The points that an agent can fork or rewind a session at.
//!
//! An agent announces each one as a cursor, before or after something in the conversation, and
//! says what it is good for. Agents mostly announce them before user messages, while Stead names
//! the last message to keep. So this also follows the order of the conversation, to tell which
//! message a cursor comes after.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use super::wire::Patch;

/// How many of the latest messages, tool calls and cursors of a running session are remembered.
/// The state is saved again and again, so it can't keep them all.
const REMEMBERED: usize = 512;

/// What one `cursor_update` says.
pub(super) struct CursorPatch {
    pub(super) id: String,
    /// Where the cursor is, or `None` when the update doesn't say it in a way Stead knows.
    pub(super) place: Option<Place>,
    pub(super) uses: Patch<Uses>,
}

/// What an agent accepts a cursor for.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub(super) struct Uses {
    pub(super) fork: bool,
    pub(super) rewind: bool,
}

/// A position right before or after something in the conversation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Place {
    pub(super) entity: Entity,
    pub(super) is_after: bool,
}

/// Something that has a place in the conversation. An id only names one together with its type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
pub(super) enum Entity {
    UserMessage(String),
    AgentMessage(String),
    AgentThought(String),
    ToolCall(String),
}

impl Entity {
    fn is_message(&self, message_id: &str) -> bool {
        match self {
            Self::UserMessage(id) | Self::AgentMessage(id) | Self::AgentThought(id) => {
                id == message_id
            }
            Self::ToolCall(_) => false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Cursors {
    /// The conversation, oldest first.
    timeline: VecDeque<Entity>,
    cursors: VecDeque<Cursor>,
    /// Whether nothing is forgotten.
    keeps_all: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Cursor {
    id: String,
    place: Option<Place>,
    uses: Uses,
}

impl Cursors {
    /// For a session that is only replayed to find one point in it, which can be far back.
    pub(super) fn of_a_replay() -> Self {
        Self {
            keeps_all: true,
            ..Self::default()
        }
    }

    /// Takes note of something the agent reported, which comes last if it is new.
    pub(super) fn saw(&mut self, entity: Entity) {
        // Most updates are about something recent.
        if !self.timeline.iter().rev().any(|seen| *seen == entity) {
            self.timeline.push_back(entity);
            self.forget_oldest();
        }
    }

    pub(super) fn update(&mut self, patch: CursorPatch) {
        let known = self.cursors.iter().position(|cursor| cursor.id == patch.id);
        let index = known.unwrap_or_else(|| {
            let cursor = Cursor {
                id: patch.id,
                place: None,
                uses: Uses::default(),
            };
            self.cursors.push_back(cursor);
            self.forget_oldest();
            self.cursors.len() - 1
        });
        let cursor = &mut self.cursors[index];
        // A cursor never moves.
        cursor.place = cursor.place.take().or(patch.place);
        if let Some(uses) = patch.uses {
            cursor.uses = uses.unwrap_or_default();
        }
    }

    fn forget_oldest(&mut self) {
        if !self.keeps_all {
            let excess = |len: usize| len.saturating_sub(REMEMBERED);
            self.timeline.drain(..excess(self.timeline.len()));
            self.cursors.drain(..excess(self.cursors.len()));
        }
    }

    /// Whether the session can be rewound to any point that Stead can name.
    pub(super) fn can_rewind(&self) -> bool {
        self.cursors.iter().any(|cursor| {
            cursor.uses.rewind && self.kept(cursor).is_some_and(|kept| self.has_message(kept))
        })
    }

    /// The cursor to fork at so that the message is the last one kept.
    pub(super) fn fork_after(&self, message_id: &str) -> Option<&str> {
        self.after(message_id, |uses| uses.fork)
    }

    /// The cursor to rewind to so that the message is the last one kept.
    pub(super) fn rewind_after(&self, message_id: &str) -> Option<&str> {
        self.after(message_id, |uses| uses.rewind)
    }

    /// Tool calls have no anchor of their own, so those between the message and the next one go
    /// with it. A cursor right after the message still comes first.
    fn after(&self, message_id: &str, is_for: impl Fn(Uses) -> bool) -> Option<&str> {
        let index = self
            .timeline
            .iter()
            .position(|entity| entity.is_message(message_id))?;
        let right_after = index + 1;
        let calls = self
            .timeline
            .iter()
            .skip(right_after)
            .take_while(|entity| matches!(entity, Entity::ToolCall(_)));
        let last = right_after + calls.count();
        let usable = self.cursors.iter().filter(|cursor| is_for(cursor.uses));
        usable
            .filter_map(|cursor| Some((self.kept(cursor)?, cursor)))
            .filter(|(kept, _)| (right_after..=last).contains(kept))
            .max_by_key(|(kept, _)| (*kept == right_after, *kept))
            .map(|(_, cursor)| cursor.id.as_str())
    }

    /// Takes note that the session was rewound to a cursor.
    pub(super) fn rewound_to(&mut self, cursor_id: &str) {
        let cursor = self.cursors.iter().find(|cursor| cursor.id == cursor_id);
        let kept = cursor.and_then(|cursor| self.kept(cursor));
        if let Some(kept) = kept {
            self.timeline.truncate(kept);
        }
        let timeline = &self.timeline;
        self.cursors.retain(|cursor| {
            let is_kept = |place: &Place| timeline.contains(&place.entity);
            cursor.id != cursor_id && cursor.place.as_ref().is_some_and(is_kept)
        });
    }

    /// How much of the timeline comes before a cursor, or `None` when its place isn't known.
    fn kept(&self, cursor: &Cursor) -> Option<usize> {
        let place = cursor.place.as_ref()?;
        let index = self
            .timeline
            .iter()
            .position(|entity| *entity == place.entity)?;
        Some(index + usize::from(place.is_after))
    }

    fn has_message(&self, kept: usize) -> bool {
        let mut before = self.timeline.iter().take(kept);
        before.any(|entity| !matches!(entity, Entity::ToolCall(_)))
    }
}
