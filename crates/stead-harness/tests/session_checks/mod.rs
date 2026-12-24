//! What the `stead_harness::reader` docs ask of every session reader, as checks that
//! `tests/readers.rs` runs on each reader's pinned sessions, and each reader's tests on
//! handwritten ones.
//!
//! The cases that depend on what a Harness writes, such as a process that died in the middle of
//! a Turn, can't be checked here. Each reader's own tests cover those.

use std::collections::{BTreeMap, BTreeSet};

use stead_harness::reader::{GrowthCheck, SessionEvent, SessionReader};
use stead_harness::{Anchor, EventKind, NativeSessionId, SubagentScope};

/// Runs [`check_session`] on every readable session in the home, and checks that each
/// Subagent's conversation comes back from only one of them, with the scope its parent's read
/// gives it. The second check leaves out a Fork without a known fork point, because what it
/// inherited can't be told from its own items.
#[allow(dead_code)] // The agy and Copilot tests run it only through `tests/readers.rs`.
pub fn check_home(reader: &dyn SessionReader) {
    let mut told_by: BTreeMap<SubagentScope, NativeSessionId> = BTreeMap::new();
    let mut started: BTreeMap<NativeSessionId, BTreeSet<SubagentScope>> = BTreeMap::new();
    let mut links = Vec::new();
    for session in reader.discover().unwrap() {
        if session.flagged.is_some() {
            continue;
        }
        let id = session.session_id;
        let starts =
            check_session(reader, &id)
                .into_iter()
                .filter_map(|event| match event.event.kind {
                    EventKind::SubagentStarted { subagent, .. } => Some(subagent),
                    _ => None,
                });
        started.insert(id.clone(), starts.collect());
        links.extend(session.parent.clone());

        // What a Fork inherited comes back from the session it was forked from too.
        let inherited = match session.fork {
            Some(fork) if fork.at.is_none() => continue,
            fork => fork.and_then(|fork| fork.at),
        };
        let events = read(reader, &id, inherited.as_ref());
        let scopes: BTreeSet<Option<SubagentScope>> =
            events.into_iter().map(|event| event.event.scope).collect();
        if let Some(subagent) = session.parent.and_then(|parent| parent.subagent) {
            assert!(
                !scopes.contains(&None) && (scopes.is_empty() || scopes.contains(&Some(subagent))),
                "{id} is a Subagent's session, but its events have the scopes {scopes:?}"
            );
        }
        for scope in scopes.into_iter().flatten() {
            if let Some(other) = told_by.insert(scope.clone(), id.clone()) {
                panic!("{other} and {id} both return the conversation of Subagent {scope}");
            }
        }
    }
    for link in links {
        // The parent can be flagged or gone.
        if let (Some(started), Some(subagent)) = (started.get(&link.session_id), link.subagent) {
            assert!(
                started.contains(&subagent),
                "{} doesn't tell that it started Subagent {subagent}",
                link.session_id
            );
        }
    }
}

/// Checks the order of a session's Turns, and that reading on from any of its anchors gives
/// exactly the later events. A new title that nothing follows may be left out of them. Returns
/// all of the session's events.
pub fn check_session(reader: &dyn SessionReader, session: &NativeSessionId) -> Vec<SessionEvent> {
    let whole = read(reader, session, None);
    check_turns(session, &whole);
    let is_title =
        |event: &SessionEvent| matches!(event.event.kind, EventKind::TitleChanged { .. });
    if let Some(last) = whole.iter().rfind(|event| !is_title(event)) {
        assert!(
            last.event.anchor.is_some(),
            "{session}: a catch-up can't go on from the last event: {last:?}"
        );
    }
    for anchor in anchors(&whole) {
        let is_at_anchor = |event: &SessionEvent| event.event.anchor.as_ref() == Some(anchor);
        let last = whole.iter().rposition(is_at_anchor).unwrap();
        let later = &whole[last + 1..];
        let rest = read(reader, session, Some(anchor));
        if rest.is_empty() && later.iter().all(is_title) {
            continue;
        }
        assert_eq!(rest, later, "{session} after {anchor:?}");
    }
    whole
}

/// Checks that the growth check agrees with what a read from the same anchor gives.
#[allow(dead_code)] // Readers that only serve Migration have no growth check.
pub fn check_growth(reader: &dyn GrowthCheck, session: &NativeSessionId) {
    for anchor in anchors(&read(reader, session, None)) {
        assert_eq!(
            reader.has_grown(session, anchor).unwrap(),
            !read(reader, session, Some(anchor)).is_empty(),
            "whether {session} has grown past {anchor:?}"
        );
    }
}

fn check_turns(session: &NativeSessionId, events: &[SessionEvent]) {
    let mut is_open = false;
    for event in events {
        let starts = match event.event.kind {
            EventKind::TurnStarted => true,
            EventKind::TurnFinished { .. } => false,
            _ => continue,
        };
        assert_eq!(
            event.event.scope, None,
            "{session}: a Subagent has no Turns: {event:?}"
        );
        assert_ne!(
            is_open, starts,
            "{session}: a Turn starts while one is open, or ends while none is: {event:?}"
        );
        is_open = starts;
    }
}

fn anchors(events: &[SessionEvent]) -> BTreeSet<&Anchor> {
    events
        .iter()
        .filter_map(|event| event.event.anchor.as_ref())
        .collect()
}

fn read(
    reader: &dyn SessionReader,
    session: &NativeSessionId,
    after: Option<&Anchor>,
) -> Vec<SessionEvent> {
    reader
        .read(session, after)
        .unwrap_or_else(|err| panic!("{session} after {after:?}: {err}"))
}
