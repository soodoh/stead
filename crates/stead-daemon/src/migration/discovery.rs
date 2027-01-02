//! The sessions in all the homes, each once, and which of them are parts of one Thread.

use std::collections::{HashMap, HashSet};

use stead_harness::{DiscoveredSession, NativeSessionId};
use stead_protocol::migration::{LeftOutSession, MissingContent};

use super::sources::{Source, harness_id, was_read};
use crate::database::migration::{Attached, SessionKey, Subagent};
use crate::t3_store::Overlay;

/// A session, in the one home that it is read from.
pub(super) struct Found {
    /// The place of its [`Source`] among them.
    pub(super) source: usize,
    pub(super) session: DiscoveredSession,
}

/// The sessions that become one Thread, in order.
pub(super) struct Unit {
    pub(super) sessions: Vec<SessionKey>,
    /// The place of T3's thread for them among T3's, if it has one.
    pub(super) t3: Option<usize>,
}

/// Everything that is there to bring in.
pub(super) struct Discovery {
    pub(super) found: HashMap<SessionKey, Found>,
    /// The Subagents and helpers that each session started, oldest first.
    pub(super) children: HashMap<SessionKey, Vec<SessionKey>>,
    /// Oldest first.
    pub(super) units: Vec<Unit>,
    /// The unit that each session is in.
    pub(super) unit_of: HashMap<SessionKey, usize>,
    /// The sessions that no Harness links to a parent, but that T3 calls or once called a
    /// Subagent's, each after the one that started it. With each is the place of T3's thread for it
    /// among T3's, if T3 was asked and still has it.
    pub(super) t3_subagents: Vec<(Option<usize>, SessionKey)>,
}

/// Lists the sessions in `sources`, and notes in the sources' reports what can't be read. It is
/// `None` when Steady stops first.
pub(super) fn discover(
    sources: &mut [Source],
    overlay: Option<&Overlay>,
    attached: &HashMap<SessionKey, Attached>,
    subagents: &HashMap<SessionKey, Subagent>,
    is_stopping: &dyn Fn() -> bool,
) -> Option<Discovery> {
    let owners = t3_owners(overlay);
    let mut found: HashMap<SessionKey, Found> = HashMap::new();
    // In the order they were found in, which the reports keep.
    let mut keys = Vec::new();
    for at in 0..sources.len() {
        if is_stopping() {
            return None;
        }
        let sessions = match sources[at].reader.sessions().discover() {
            Ok(sessions) => sessions,
            Err(error) => {
                sources[at].report.failed = Some(error.to_string());
                continue;
            }
        };
        for session in sessions {
            sources[at].report.sessions += 1;
            let key = (sources[at].harness.to_owned(), session.session_id.clone());
            let candidate = Found {
                source: at,
                session,
            };
            let Some(known) = found.get(&key) else {
                keys.push(key.clone());
                found.insert(key, candidate);
                continue;
            };
            if candidate.session.parent.is_none() {
                sources[at].report.duplicates_collapsed += 1;
            }
            if is_better(&candidate, known, attached.get(&key), sources) {
                found.insert(key, candidate);
            }
        }
    }

    for key in &keys {
        let Found { source, session } = &found[key];
        let report = &mut sources[*source].report;
        if owners.contains_key(key) {
            report.duplicates_collapsed += 1;
        }
        if let Some(reason) = &session.flagged {
            report.flagged.push(left_out(key, reason.to_string()));
        }
    }

    let mut discovery = Discovery {
        children: children(&keys, &found),
        found,
        units: Vec::new(),
        unit_of: HashMap::new(),
        t3_subagents: Vec::new(),
    };
    for key in &keys {
        // An earlier run brought these in.
        if !subagents.contains_key(key)
            && let Some(reason) = discovery.why_orphaned(key)
        {
            let report = &mut sources[discovery.found[key].source].report;
            report.skipped.push(left_out(key, reason));
        }
    }
    discovery.group(&keys, sources, overlay, &owners, attached, subagents);
    Some(discovery)
}

pub(super) fn left_out(key: &SessionKey, reason: impl Into<String>) -> LeftOutSession {
    LeftOutSession {
        session_id: key.1.to_string(),
        reason: reason.into(),
    }
}

/// The T3 thread that each session belongs to, also those of Harnesses that this run doesn't read:
/// an earlier one can have. A session that several have is the oldest one's.
fn t3_owners(overlay: Option<&Overlay>) -> HashMap<SessionKey, usize> {
    let mut owners = HashMap::new();
    let threads = overlay.map_or(&[][..], |overlay| &overlay.threads);
    for (at, thread) in threads.iter().enumerate() {
        for session in &thread.sessions {
            if let Some(harness) = session.harness.map(harness_id) {
                let key = (harness.to_owned(), session.native_id.clone());
                owners.entry(key).or_insert(at);
            }
        }
    }
    owners
}

/// Whether a second copy of a session is the one to read: the one in the home that its Thread goes
/// on in, or else the one that was written to last.
fn is_better(
    candidate: &Found,
    known: &Found,
    attached: Option<&Attached>,
    sources: &[Source],
) -> bool {
    if let Some(key) = attached.and_then(|attached| attached.continuation_key.as_ref()) {
        let is_its_home = |found: &Found| sources[found.source].key == *key;
        if is_its_home(known) != is_its_home(candidate) {
            return is_its_home(candidate);
        }
    }
    let is_readable = |found: &Found| found.session.flagged.is_none();
    (is_readable(candidate), candidate.session.updated_at)
        > (is_readable(known), known.session.updated_at)
}

fn children(
    keys: &[SessionKey],
    found: &HashMap<SessionKey, Found>,
) -> HashMap<SessionKey, Vec<SessionKey>> {
    let mut children: HashMap<SessionKey, Vec<SessionKey>> = HashMap::new();
    for key in keys {
        if let Some(parent) = &found[key].session.parent {
            let parent = (key.0.clone(), parent.session_id.clone());
            children.entry(parent).or_default().push(key.clone());
        }
    }
    for of_parent in children.values_mut() {
        of_parent.sort_by_key(|key| found[key].session.created_at);
    }
    children
}

impl Discovery {
    /// Whether a program is writing to `key` or to one of its Subagents.
    pub(super) fn is_being_written(&self, key: &SessionKey) -> bool {
        let mut left = vec![key];
        let mut seen = HashSet::new();
        while let Some(key) = left.pop() {
            if !seen.insert(key) {
                continue;
            }
            let is_written = |found: &Found| found.session.being_written;
            if self.found.get(key).is_some_and(is_written) {
                return true;
            }
            left.extend(self.children.get(key).into_iter().flatten());
        }
        false
    }

    /// Why a Subagent can't be nested in the ones above it, if it can't. It belongs to a Thread that
    /// can't be told or read, and is never one itself.
    fn why_orphaned(&self, key: &SessionKey) -> Option<&'static str> {
        let session = &self.found[key].session;
        if session.flagged.is_some() {
            return None;
        }
        let mut seen = HashSet::from([&session.session_id]);
        let mut parent = session.parent.as_ref();
        while let Some(link) = parent {
            if !seen.insert(&link.session_id) {
                return Some("the sessions that started it started each other");
            }
            let Some(above) = self.found.get(&beside(key, &link.session_id)) else {
                return Some("a session that started it is gone");
            };
            if above.session.flagged.is_some() {
                return Some("a session that started it can't be read");
            }
            parent = above.session.parent.as_ref();
        }
        None
    }

    /// Sorts the sessions into units, and reports T3's threads whose sessions are gone.
    fn group(
        &mut self,
        keys: &[SessionKey],
        sources: &mut [Source],
        overlay: Option<&Overlay>,
        owners: &HashMap<SessionKey, usize>,
        attached: &HashMap<SessionKey, Attached>,
        subagents: &HashMap<SessionKey, Subagent>,
    ) {
        let mut units = Vec::new();
        for (at, thread) in overlay
            .map_or(&[][..], |overlay| &overlay.threads)
            .iter()
            .enumerate()
        {
            let of_thread: Vec<(SessionKey, &str)> = thread
                .sessions
                .iter()
                .filter_map(|session| {
                    let key = (
                        harness_id(session.harness?).to_owned(),
                        session.native_id.clone(),
                    );
                    (owners.get(&key) == Some(&at)).then_some((key, session.instance.as_str()))
                })
                .collect();
            let is_there = |key: &SessionKey| {
                self.found.contains_key(key)
                    || attached.contains_key(key)
                    || subagents.contains_key(key)
            };
            // Nobody knows about the sessions of a Harness or home that this run didn't read.
            let is_read =
                |(key, instance): &(SessionKey, &str)| was_read(sources, &key.0, instance);
            if let Some((first, instance)) = of_thread.first()
                && of_thread.iter().all(is_read)
                && !of_thread.iter().any(|(key, _)| is_there(key))
            {
                report_missing(sources, first, instance, &thread.id, &thread.title);
                continue;
            }
            // A session that its Harness calls a Subagent's is one, whatever T3 made of it.
            let is_root = |key: &SessionKey| {
                let started = |found: &Found| found.session.parent.is_some();
                is_there(key) && !self.found.get(key).is_some_and(started)
            };
            let sessions = of_thread.into_iter().map(|(key, _)| key).filter(is_root);
            // Once a session is in a Thread as a Subagent's, it stays one.
            let (nested, sessions): (Vec<SessionKey>, Vec<SessionKey>) = sessions
                .partition(|key| thread.subagent_of.is_none() && subagents.contains_key(key));
            self.t3_subagents
                .extend(nested.into_iter().map(|key| (None, key)));
            if sessions.is_empty() {
                continue;
            }
            if thread.subagent_of.is_some() {
                let sessions = sessions.into_iter();
                self.t3_subagents
                    .extend(sessions.map(|key| (Some(at), key)));
            } else {
                units.push(Unit {
                    sessions,
                    t3: Some(at),
                });
            }
        }
        for key in keys {
            if owners.contains_key(key) || self.found[key].session.parent.is_some() {
                continue;
            }
            if subagents.contains_key(key) {
                self.t3_subagents.push((None, key.clone()));
            } else {
                units.push(Unit {
                    sessions: vec![key.clone()],
                    t3: None,
                });
            }
        }
        // One above another can be as old, or even newer.
        self.t3_subagents
            .sort_by_key(|(t3, _)| t3.map_or(0, |at| t3_depth(overlay, at)));
        // Threads are listed in the order that they are made in.
        units.sort_by_key(|unit| {
            let first = unit.sessions.iter().find_map(|key| self.found.get(key));
            first.and_then(|found| found.session.created_at)
        });
        for (at, unit) in units.iter().enumerate() {
            let keys = unit.sessions.iter().cloned();
            self.unit_of.extend(keys.map(|key| (key, at)));
        }
        self.units = units;
    }
}

/// How many T3 threads are above the one at `at`.
fn t3_depth(overlay: Option<&Overlay>, mut at: usize) -> usize {
    let threads = overlay.map_or(&[][..], |overlay| &overlay.threads);
    let mut depth = 0;
    // No more are above it than there are, unless they started each other.
    while depth < threads.len()
        && let Some(parent) = &threads[at].subagent_of
        && let Some(above) = threads.iter().position(|thread| thread.id == *parent)
    {
        at = above;
        depth += 1;
    }
    depth
}

/// Reports a T3 thread none of whose sessions are left, for the home that its first one was in. If
/// that home couldn't be read, nobody knows whether they are gone.
fn report_missing(
    sources: &mut [Source],
    first: &SessionKey,
    instance: &str,
    thread_id: &str,
    title: &str,
) {
    let of_harness = |source: &Source| source.harness == first.0;
    let has_instance = |source: &Source| source.instances.iter().any(|known| known == instance);
    let at = sources
        .iter()
        .position(|source| of_harness(source) && has_instance(source))
        .or_else(|| sources.iter().position(of_harness));
    if let Some(source) = at.map(|at| &mut sources[at])
        && source.report.failed.is_none()
    {
        source.report.missing_content.push(MissingContent {
            thread_id: thread_id.to_owned(),
            title: title.to_owned(),
        });
    }
}

/// The key of `session` in the same Harness as `key`.
pub(super) fn beside(key: &SessionKey, session: &NativeSessionId) -> SessionKey {
    (key.0.clone(), session.clone())
}

#[cfg(test)]
mod tests {
    use stead_harness::{FlagReason, ParentLink};

    use super::*;

    /// Subagents, each by its name with that of the session that started it, and those that can't be
    /// read.
    fn discovery(links: &[(&str, Option<&str>)], flagged: &[&str]) -> Discovery {
        let found = links.iter().map(|(name, parent)| {
            let mut session = DiscoveredSession::new(NativeSessionId::new(*name));
            session.parent = parent.map(|parent| ParentLink {
                session_id: NativeSessionId::new(parent),
                subagent: None,
            });
            let is_flagged = flagged.contains(name);
            session.flagged = is_flagged.then_some(FlagReason::MissingTranscript);
            (key(name), Found { source: 0, session })
        });
        Discovery {
            found: found.collect(),
            children: HashMap::new(),
            units: Vec::new(),
            unit_of: HashMap::new(),
            t3_subagents: Vec::new(),
        }
    }

    fn key(name: &str) -> SessionKey {
        ("agy".to_owned(), NativeSessionId::new(name))
    }

    #[test]
    fn a_subagent_is_orphaned_by_whatever_is_wrong_above_it() {
        let nested = [("root", None), ("b", Some("root")), ("c", Some("b"))];
        let why = |flagged: &[&str], name| discovery(&nested, flagged).why_orphaned(&key(name));
        assert_eq!(why(&[], "c"), None);
        assert_eq!(why(&[], "root"), None);
        for flagged in ["b", "root"] {
            let reason = Some("a session that started it can't be read");
            assert_eq!(why(&[flagged], "c"), reason, "{flagged}");
        }
        // That one is reported as such.
        assert_eq!(why(&["b"], "b"), None);

        let gone = discovery(&[("b", Some("root")), ("c", Some("b"))], &[]);
        for name in ["b", "c"] {
            let reason = gone.why_orphaned(&key(name));
            assert_eq!(reason, Some("a session that started it is gone"));
        }
        let circle = discovery(&[("b", Some("c")), ("c", Some("b"))], &[]);
        let reason = circle.why_orphaned(&key("b"));
        assert_eq!(
            reason,
            Some("the sessions that started it started each other")
        );
    }
}
