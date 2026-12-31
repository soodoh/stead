//! The sessions in all the homes, each once, and which of them are parts of one Thread.

use std::collections::{HashMap, HashSet};

use stead_harness::{DiscoveredSession, NativeSessionId};
use stead_protocol::migration::{LeftOutSession, MissingContent};

use super::sources::{Source, harness_id};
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

/// Lists the sessions in `sources`, and notes in the sources' reports what can't be read.
pub(super) fn discover(
    sources: &mut [Source],
    overlay: Option<&Overlay>,
    attached: &HashMap<SessionKey, Attached>,
    subagents: &HashMap<SessionKey, Subagent>,
) -> Discovery {
    let owners = t3_owners(sources, overlay);
    let mut found: HashMap<SessionKey, Found> = HashMap::new();
    // In the order they were found in, which the reports keep.
    let mut keys = Vec::new();
    for at in 0..sources.len() {
        let sessions = match sources[at].reader.sessions().discover() {
            Ok(sessions) => sessions,
            Err(error) => {
                sources[at].report.failed = Some(error.to_string());
                continue;
            }
        };
        for session in sessions {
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
    discovery.report_orphans(&keys, sources, attached, subagents);
    discovery.group(&keys, sources, overlay, &owners, attached, subagents);
    discovery
}

pub(super) fn left_out(key: &SessionKey, reason: impl Into<String>) -> LeftOutSession {
    LeftOutSession {
        session_id: key.1.to_string(),
        reason: reason.into(),
    }
}

/// The T3 thread that each session of the Harnesses in `sources` belongs to. A session that several
/// have is the oldest one's.
fn t3_owners(sources: &[Source], overlay: Option<&Overlay>) -> HashMap<SessionKey, usize> {
    let wanted: HashSet<&str> = sources.iter().map(|source| source.harness).collect();
    let mut owners = HashMap::new();
    let threads = overlay.map_or(&[][..], |overlay| &overlay.threads);
    for (at, thread) in threads.iter().enumerate() {
        for session in &thread.sessions {
            if let Some(harness) = session.harness.map(harness_id)
                && wanted.contains(harness)
            {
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
    /// The session at the top of the one that started `key`, which may not have been found.
    fn root_of(&self, key: &SessionKey) -> SessionKey {
        let mut root = key.clone();
        let mut seen = HashSet::new();
        while seen.insert(root.clone())
            && let Some(found) = self.found.get(&root)
            && let Some(parent) = &found.session.parent
        {
            root = (root.0, parent.session_id.clone());
        }
        root
    }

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

    /// Reports the Subagents whose parent has no Thread and gets none. They belong to a Thread that there
    /// isn't, and are never one themselves.
    fn report_orphans(
        &self,
        keys: &[SessionKey],
        sources: &mut [Source],
        attached: &HashMap<SessionKey, Attached>,
        subagents: &HashMap<SessionKey, Subagent>,
    ) {
        for key in keys {
            let Found { source, session } = &self.found[key];
            if session.parent.is_none() || session.flagged.is_some() || subagents.contains_key(key)
            {
                continue;
            }
            let root = self.root_of(key);
            let reason = match self.found.get(&root) {
                Some(root) if root.session.flagged.is_some() => {
                    "the session that started it can't be read"
                }
                Some(_) => continue,
                None if attached.contains_key(&root) => continue,
                None => "the session that started it is gone",
            };
            sources[*source].report.skipped.push(left_out(key, reason));
        }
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
            if let Some((first, instance)) = of_thread.first()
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
