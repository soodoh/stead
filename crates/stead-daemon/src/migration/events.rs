//! A session's events and those of its Subagents, in the order that the Thread log has them in.

use stead_harness::{Event, EventKind, SessionEvent, SubagentOutcome, SubagentScope, Timestamp};

/// The scope that the events of a Subagent's own session have, or `other` where they have none.
pub(super) fn scope_of(events: &[SessionEvent], other: &str) -> SubagentScope {
    let scope = events.iter().find_map(|event| event.event.scope.clone());
    scope.unwrap_or_else(|| SubagentScope::new(other))
}

/// The events of a session as those of the Subagent `scope`. One that ran by itself has Turns,
/// which a Subagent doesn't.
pub(super) fn within(scope: &SubagentScope, events: Vec<SessionEvent>) -> Vec<SessionEvent> {
    let is_turn = |event: &SessionEvent| {
        matches!(
            event.event.kind,
            EventKind::TurnStarted { .. } | EventKind::TurnFinished { .. }
        )
    };
    let mut events = events;
    events.retain(|event| !is_turn(event));
    for event in &mut events {
        event.event.scope.get_or_insert_with(|| scope.clone());
    }
    events
}

/// Puts the events of the Subagent `scope` among those of the session that started it: where it
/// started, or else, for one that `has_started` before, where it ended this time, or first. A
/// Subagent whose start nothing tells of comes last, [`introduced`] below `above`.
pub(super) fn insert_subagent(
    events: &mut Vec<SessionEvent>,
    scope: &SubagentScope,
    of_subagent: Vec<SessionEvent>,
    has_started: bool,
    description: &str,
    above: Option<&SubagentScope>,
) {
    if of_subagent.is_empty() {
        return;
    }
    let position = |is_it: fn(&EventKind) -> Option<&SubagentScope>| {
        events
            .iter()
            .position(|event| is_it(&event.event.kind) == Some(scope))
    };
    let start = position(|kind| match kind {
        EventKind::SubagentStarted { subagent, .. } => Some(subagent),
        _ => None,
    });
    let end = position(|kind| match kind {
        EventKind::SubagentFinished { subagent, .. } => Some(subagent),
        _ => None,
    });
    let at = match (start, end) {
        (Some(start), _) => start + 1,
        (None, end) if has_started => end.unwrap_or(0),
        _ => {
            events.extend(introduced(scope, of_subagent, description, above));
            return;
        }
    };
    events.splice(at..at, of_subagent);
}

/// The events of a Subagent between a start and an end that no Harness recorded, with `description`.
/// The Subagent `above` started it, or else the session's own agent.
pub(super) fn introduced(
    scope: &SubagentScope,
    of_subagent: Vec<SessionEvent>,
    description: &str,
    above: Option<&SubagentScope>,
) -> Vec<SessionEvent> {
    let unrecorded = |timestamp: Option<Timestamp>, kind| {
        let mut event = Event::new(kind);
        event.scope = above.cloned();
        SessionEvent { timestamp, event }
    };
    let started = EventKind::SubagentStarted {
        subagent: scope.clone(),
        call_id: None,
        description: description.to_owned(),
        agent_type: None,
        prompt: None,
    };
    let finished = EventKind::SubagentFinished {
        subagent: scope.clone(),
        outcome: SubagentOutcome::Completed,
        result: None,
    };
    let first = of_subagent.first().and_then(|event| event.timestamp);
    let last = of_subagent.last().and_then(|event| event.timestamp);
    let mut events = vec![unrecorded(first, started)];
    events.extend(of_subagent);
    events.push(unrecorded(last, finished));
    events
}

/// Gives each event that the Harness recorded no time for the one of the event before it, or
/// `start`.
pub(super) fn fill_times(events: &mut [SessionEvent], start: Option<Timestamp>) {
    let mut last = start;
    for event in events {
        last = event.timestamp.or(last);
        event.timestamp = last;
    }
}
