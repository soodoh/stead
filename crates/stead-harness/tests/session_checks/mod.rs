//! What the `stead_harness::reader` docs ask of every session reader, as checks that
//! `tests/readers.rs` runs on each reader's pinned sessions, and each reader's tests on
//! handwritten ones. `examples/session_check.rs` runs them on real sessions, so it gets the
//! broken [`Rule`] back instead of a panic whose message quotes the session.
//!
//! The cases that depend on what a Harness writes, such as a process that died in the middle of
//! a Turn, can't be checked here. Each reader's own tests cover those.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use stead_harness::reader::{
    DiscoveredSession, GrowthCheck, ParentLink, SessionEvent, SessionReader,
};
use stead_harness::{Anchor, EventKind, NativeSessionId, SubagentScope};

/// What a session can break.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    SubagentTurn,
    TurnOrder,
    LastAnchor,
    CatchUp,
    Growth,
    SubagentSession,
    SubagentTwice,
    SubagentStart,
}

impl Rule {
    /// What is wrong, in words that hold nothing from the session.
    #[allow(dead_code)] // Only the `session_check` example prints it.
    pub fn description(self) -> &'static str {
        match self {
            Self::SubagentTurn => "a Subagent has a Turn",
            Self::TurnOrder => "Turns overlap, or one ends that never started",
            Self::LastAnchor => "the last event has no anchor",
            Self::CatchUp => "a read from an anchor doesn't give the later events",
            Self::Growth => "the growth check disagrees with the read",
            Self::SubagentSession => "a Subagent's session has events outside its scope",
            Self::SubagentTwice => "two sessions return one Subagent's conversation",
            Self::SubagentStart => "a parent doesn't tell that it started a Subagent",
        }
    }
}

/// A broken [`Rule`]. Its `Display` quotes the session.
#[allow(dead_code)] // Only the `session_check` example reads the parts.
pub struct Broken {
    pub session: NativeSessionId,
    pub rule: Rule,
    detail: String,
}

impl Broken {
    fn new(session: &NativeSessionId, rule: Rule, detail: String) -> Self {
        Self {
            session: session.clone(),
            rule,
            detail,
        }
    }
}

impl fmt::Display for Broken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

/// Runs [`check_session`] on every readable session in the home, and checks the rules that
/// take the whole home, which [`HomeRules`] has.
#[allow(dead_code)] // The agy and Copilot tests run it only through `tests/readers.rs`.
pub fn check_home(reader: &dyn SessionReader) {
    let mut home = HomeRules::default();
    for session in reader.discover().unwrap() {
        if session.flagged.is_some() {
            continue;
        }
        let whole = check_session(reader, &session.session_id);
        home.add(reader, &session, &whole)
            .unwrap_or_else(|broken| panic!("{broken}"));
    }
    if let Some(broken) = home.finish().first() {
        panic!("{broken}");
    }
}

/// Checks that each Subagent's conversation comes back from only one session of a home, with
/// the scope its parent's read gives it, and that its parent tells it started it. The first leaves
/// out a Fork without a known fork point, because what it inherited can't be told from its own
/// items.
#[derive(Default)]
#[allow(dead_code)] // As `check_home`.
pub struct HomeRules {
    told_by: BTreeMap<SubagentScope, NativeSessionId>,
    started: BTreeMap<NativeSessionId, BTreeSet<SubagentScope>>,
    links: Vec<(NativeSessionId, ParentLink)>,
}

#[allow(dead_code)] // As `check_home`.
impl HomeRules {
    /// Adds a readable session, of which `whole` is the whole read.
    pub fn add(
        &mut self,
        reader: &dyn SessionReader,
        session: &DiscoveredSession,
        whole: &[SessionEvent],
    ) -> Result<(), Broken> {
        let id = &session.session_id;
        let starts = whole.iter().filter_map(|event| match &event.event.kind {
            EventKind::SubagentStarted { subagent, .. } => Some(subagent.clone()),
            _ => None,
        });
        self.started.insert(id.clone(), starts.collect());
        self.links
            .extend(session.parent.clone().map(|link| (id.clone(), link)));

        // What a Fork inherited comes back from the session it was forked from too.
        let inherited = match &session.fork {
            Some(fork) if fork.at.is_none() => return Ok(()),
            fork => fork.as_ref().and_then(|fork| fork.at.as_ref()),
        };
        let events = try_read(reader, id, inherited)?;
        let scopes: BTreeSet<Option<SubagentScope>> =
            events.into_iter().map(|event| event.event.scope).collect();
        // Every scope is noted even so, for the sessions that come after.
        let mut broken = None;
        let parent = session.parent.as_ref();
        if let Some(subagent) = parent.and_then(|parent| parent.subagent.as_ref())
            && (scopes.contains(&None)
                || !(scopes.is_empty() || scopes.contains(&Some(subagent.clone()))))
        {
            let detail =
                format!("{id} is a Subagent's session, but its events have the scopes {scopes:?}");
            broken = Some(Broken::new(id, Rule::SubagentSession, detail));
        }
        for scope in scopes.into_iter().flatten() {
            if let Some(other) = self.told_by.insert(scope.clone(), id.clone()) {
                let detail =
                    format!("{other} and {id} both return the conversation of Subagent {scope}");
                broken.get_or_insert_with(|| Broken::new(id, Rule::SubagentTwice, detail));
            }
        }
        broken.map_or(Ok(()), Err)
    }

    /// What only shows once every session is added.
    pub fn finish(self) -> Vec<Broken> {
        let untold = self.links.into_iter().filter_map(|(child, link)| {
            // The parent can be flagged or gone.
            let started = self.started.get(&link.session_id)?;
            let subagent = link.subagent?;
            let detail = format!(
                "{} doesn't tell that it started Subagent {subagent}",
                link.session_id
            );
            (!started.contains(&subagent)).then(|| Broken::new(&child, Rule::SubagentStart, detail))
        });
        untold.collect()
    }
}

/// Checks the order of a session's Turns, and that reading on from any of its anchors gives
/// exactly the later events. A new title that nothing follows may be left out of them. Returns
/// all of the session's events.
pub fn check_session(reader: &dyn SessionReader, session: &NativeSessionId) -> Vec<SessionEvent> {
    let whole = read(reader, session, None);
    session_rules(reader, session, &whole, anchors(&whole))
        .unwrap_or_else(|broken| panic!("{broken}"));
    whole
}

/// [`check_session`] for the whole read of a session, reading on from each of `anchors`.
pub fn session_rules<'a>(
    reader: &dyn SessionReader,
    session: &NativeSessionId,
    whole: &[SessionEvent],
    anchors: impl IntoIterator<Item = &'a Anchor>,
) -> Result<(), Broken> {
    check_turns(session, whole)?;
    let is_title =
        |event: &SessionEvent| matches!(event.event.kind, EventKind::TitleChanged { .. });
    if let Some(last) = whole.iter().rfind(|event| !is_title(event))
        && last.event.anchor.is_none()
    {
        let detail = format!("{session}: a catch-up can't go on from the last event: {last:?}");
        return Err(Broken::new(session, Rule::LastAnchor, detail));
    }
    for anchor in anchors {
        let is_at_anchor = |event: &SessionEvent| event.event.anchor.as_ref() == Some(anchor);
        let last = whole.iter().rposition(is_at_anchor).unwrap();
        let later = &whole[last + 1..];
        let rest = try_read(reader, session, Some(anchor))?;
        if rest.is_empty() && later.iter().all(is_title) {
            continue;
        }
        if rest != later {
            let detail =
                format!("{session} after {anchor:?}: read {rest:#?}, but the whole has {later:#?}");
            return Err(Broken::new(session, Rule::CatchUp, detail));
        }
    }
    Ok(())
}

/// Checks that the growth check agrees with what a read from the same anchor gives.
#[allow(dead_code)] // Readers that only serve Migration have no growth check.
pub fn check_growth(reader: &dyn GrowthCheck, session: &NativeSessionId) {
    let whole = read(reader, session, None);
    growth_rule(reader, session, anchors(&whole)).unwrap_or_else(|broken| panic!("{broken}"));
}

/// [`check_growth`] at each of `anchors`.
#[allow(dead_code)] // As `check_growth`.
pub fn growth_rule<'a>(
    reader: &dyn GrowthCheck,
    session: &NativeSessionId,
    anchors: impl IntoIterator<Item = &'a Anchor>,
) -> Result<(), Broken> {
    for anchor in anchors {
        let grown = reader.has_grown(session, anchor);
        let rest = try_read(reader, session, Some(anchor))?;
        if !matches!(grown, Ok(grown) if grown != rest.is_empty()) {
            let detail = format!(
                "whether {session} has grown past {anchor:?}: {grown:?}, but a read gives {rest:?}"
            );
            return Err(Broken::new(session, Rule::Growth, detail));
        }
    }
    Ok(())
}

fn check_turns(session: &NativeSessionId, events: &[SessionEvent]) -> Result<(), Broken> {
    let mut is_open = false;
    for event in events {
        let starts = match event.event.kind {
            EventKind::TurnStarted { .. } => true,
            EventKind::TurnFinished { .. } => false,
            _ => continue,
        };
        if event.event.scope.is_some() {
            let detail = format!("{session}: a Subagent has no Turns: {event:?}");
            return Err(Broken::new(session, Rule::SubagentTurn, detail));
        }
        if is_open == starts {
            let detail = format!(
                "{session}: a Turn starts while one is open, or ends while none is: {event:?}"
            );
            return Err(Broken::new(session, Rule::TurnOrder, detail));
        }
        is_open = starts;
    }
    Ok(())
}

/// The anchors of the events, each once.
pub fn anchors(events: &[SessionEvent]) -> BTreeSet<&Anchor> {
    events
        .iter()
        .filter_map(|event| event.event.anchor.as_ref())
        .collect()
}

/// A read that a rule makes from `after`, which the reader has to answer.
fn try_read(
    reader: &dyn SessionReader,
    session: &NativeSessionId,
    after: Option<&Anchor>,
) -> Result<Vec<SessionEvent>, Broken> {
    reader.read(session, after).map_err(|err| {
        let detail = format!("{session} after {after:?}: {err}");
        Broken::new(session, Rule::CatchUp, detail)
    })
}

fn read(
    reader: &dyn SessionReader,
    session: &NativeSessionId,
    after: Option<&Anchor>,
) -> Vec<SessionEvent> {
    try_read(reader, session, after).unwrap_or_else(|broken| panic!("{broken}"))
}
