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
    /// A user message that started a Turn, by the command that sent it. The agent can do things
    /// about it before it says what the message is called.
    Prompt(String),
}

impl Entity {
    fn is_message(&self, message_id: &str) -> bool {
        match self {
            Self::UserMessage(id) | Self::AgentMessage(id) | Self::AgentThought(id) => {
                id == message_id
            }
            Self::ToolCall(_) | Self::Prompt(_) => false,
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

    /// Takes note of something the agent reported, which comes last if it is new. Returns whether
    /// it is.
    pub(super) fn saw(&mut self, entity: Entity) -> bool {
        // Most updates are about something recent.
        let is_new = !self.timeline.iter().rev().any(|seen| *seen == entity);
        if is_new {
            self.timeline.push_back(entity);
            self.forget_oldest();
        }
        is_new
    }

    /// Takes note of what a prompt's message is called, or that the agent refused it. The message
    /// belongs where its Turn started, if that is known.
    pub(super) fn name_prompt(&mut self, command_id: &str, message_id: Option<String>) {
        let prompt = Entity::Prompt(command_id.to_owned());
        let place = self.timeline.iter().position(|seen| *seen == prompt);
        let message = message_id.map(Entity::UserMessage);
        match (place, message) {
            (Some(place), Some(message)) => {
                let echo = self.timeline.iter().position(|seen| *seen == message);
                self.timeline[place] = message;
                if let Some(echo) = echo {
                    self.timeline.remove(echo);
                }
            }
            (Some(place), None) => {
                self.timeline.remove(place);
            }
            (None, Some(message)) => {
                self.saw(message);
            }
            (None, None) => {}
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
        // The latest are the likeliest.
        self.cursors.iter().rev().any(|cursor| {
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
    /// with it. A cursor right after the message still comes first. A thought can share the id of
    /// the message that follows it, which is then the one to keep.
    fn after(&self, message_id: &str, is_for: impl Fn(Uses) -> bool) -> Option<&str> {
        let index = self
            .timeline
            .iter()
            .rposition(|entity| entity.is_message(message_id))?;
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

    /// Whether `message_id` is still present in the kept conversation timeline.
    pub(super) fn contains_user_message(&self, message_id: &str) -> bool {
        self.timeline
            .iter()
            .any(|entity| matches!(entity, Entity::UserMessage(id) if id == message_id))
    }

    /// Takes note that the session was rewound to a cursor, returning whether the cursor's place
    /// in the timeline was known. If its place isn't known, neither is what is left, and only what
    /// the agent reports from now on counts.
    pub(super) fn rewound_to(&mut self, cursor_id: &str) -> bool {
        let cursor = self.cursors.iter().find(|cursor| cursor.id == cursor_id);
        let kept = cursor.and_then(|cursor| self.kept(cursor));
        self.timeline.truncate(kept.unwrap_or(0));
        let timeline = &self.timeline;
        self.cursors.retain(|cursor| {
            let is_kept = |place: &Place| timeline.contains(&place.entity);
            cursor.id != cursor_id && cursor.place.as_ref().is_some_and(is_kept)
        });
        kept.is_some()
    }

    /// How much of the timeline comes before a cursor, or `None` when its place isn't known.
    fn kept(&self, cursor: &Cursor) -> Option<usize> {
        let place = cursor.place.as_ref()?;
        let index = self
            .timeline
            .iter()
            .rposition(|entity| *entity == place.entity)?;
        Some(index + usize::from(place.is_after))
    }

    /// Whether what is kept ends with a message, apart from the tool calls that go with it.
    fn has_message(&self, kept: usize) -> bool {
        let mut before = self.timeline.iter().take(kept).rev();
        let last = before.find(|entity| !matches!(entity, Entity::ToolCall(_)));
        last.is_some_and(|entity| !matches!(entity, Entity::Prompt(_)))
    }
}
