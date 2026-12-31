//! In-memory tracker of active Views reported by connected clients via
//! [`RequestBody::ViewActivity`](stead_protocol::request::RequestBody::ViewActivity) and closed
//! via [`RequestBody::ViewClose`](stead_protocol::request::RequestBody::ViewClose) or disconnect.
//!
//! It tracks only `{object, focused, last_input}` (plus a Steady-clock activity timestamp) with no
//! multiplexer state (ADR 0004), and exposes queries for fetch-while-viewed and notifications.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use stead_protocol::Timestamp;
use stead_protocol::project::ProjectId;
use stead_protocol::request::ViewedObject;
use stead_protocol::thread_log::ThreadId;

use crate::connections::ConnectionId;

/// How long after its last input a focused View counts as being looked at.
pub const ACTIVE_WINDOW: Duration = Duration::from_secs(2 * 60);

/// One connection's recorded state for a single open View.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewState {
    /// Whether the View is in the focused Pane while the client's terminal has focus.
    pub focused: bool,
    /// The latest `last_input` timestamp reported by the client (on the client's clock).
    pub last_input: Timestamp,
    /// When this View was first reported or last saw `last_input` advance, on Steady's clock.
    /// A client's first report is clamped to `last_input.min(now)` so skewed clocks cannot keep
    /// notifications suppressed indefinitely and stale timestamps remain stale.
    pub active_at: Timestamp,
}

impl ViewState {
    /// Whether the View has the focus and saw activity within `window` of Steady time `now`.
    pub fn is_focused_and_active(&self, now: Timestamp, window: Duration) -> bool {
        let window_millis = i64::try_from(window.as_millis()).unwrap_or(i64::MAX);
        let idle = now
            .unix_millis()
            .saturating_sub(self.active_at.unix_millis());
        self.focused && idle <= window_millis
    }
}

type ChangeListener = Arc<dyn Fn() + Send + Sync>;
type LookListener = Arc<dyn Fn(&ViewedObject) + Send + Sync>;

#[derive(Default)]
struct Inner {
    by_connection: BTreeMap<ConnectionId, BTreeMap<ViewedObject, ViewState>>,
    /// When each connection last saw activity in any View, on Steady's clock. It outlasts the View.
    active_at: BTreeMap<ConnectionId, Timestamp>,
    listeners: Vec<ChangeListener>,
    look_listeners: Vec<LookListener>,
}

/// Thread-safe in-memory tracker of every connected client's open Views.
#[derive(Default)]
pub struct ViewActivityTracker(Mutex<Inner>);

impl ViewActivityTracker {
    /// Creates an empty tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `listener`, called (with no lock held) whenever the set of viewed Projects or
    /// Threads changes (an object gains its first viewer or loses its last).
    pub fn on_change(&self, listener: impl Fn() + Send + Sync + 'static) {
        self.lock().listeners.push(Arc::new(listener));
    }

    /// Registers `listener`, called (with no lock held) with an object whenever the user turns to a
    /// View of it: the View gains the focus, or a focused one sees input again after being idle for
    /// [`ACTIVE_WINDOW`].
    ///
    /// A View that is new and already focused counts only when it is active. A client that
    /// reconnects reports its Views again, also when nobody is there.
    pub fn on_look(&self, listener: impl Fn(&ViewedObject) + Send + Sync + 'static) {
        self.lock().look_listeners.push(Arc::new(listener));
    }

    /// Records a `view_activity` report from `conn` for `object` at Steady time `now`.
    /// Unknown (`Unsupported`) objects are ignored.
    pub fn report(
        &self,
        conn: ConnectionId,
        object: ViewedObject,
        focused: bool,
        last_input: Timestamp,
        now: Timestamp,
    ) {
        if matches!(object, ViewedObject::Unsupported) {
            return;
        }
        let (notify, looked_at) = {
            let mut inner = self.lock();
            let before = is_tracked(&object).then(|| is_viewed_locked(&inner, &object));
            let views = inner.by_connection.entry(conn).or_default();
            let previous = views.get(&object).copied();
            let state = match previous {
                None => ViewState {
                    focused,
                    last_input,
                    active_at: last_input.min(now),
                },
                Some(prev) => {
                    let advanced = last_input > prev.last_input;
                    ViewState {
                        focused,
                        last_input: prev.last_input.max(last_input),
                        active_at: if advanced { now } else { prev.active_at },
                    }
                }
            };
            views.insert(object.clone(), state);
            let active_at = inner.active_at.entry(conn).or_insert(state.active_at);
            *active_at = state.active_at.max(*active_at);
            let gained_focus = previous.is_some_and(|previous| !previous.focused && focused);
            let was_active =
                previous.is_some_and(|previous| previous.is_focused_and_active(now, ACTIVE_WINDOW));
            let became_active = !was_active && state.is_focused_and_active(now, ACTIVE_WINDOW);
            let looked_at = if gained_focus || became_active {
                inner.look_listeners.clone()
            } else {
                Vec::new()
            };
            (before.is_some_and(|was_viewed| !was_viewed), looked_at)
        };
        if notify {
            self.notify_listeners();
        }
        for listener in looked_at {
            listener(&object);
        }
    }

    /// Removes `conn`'s open View of `object`, if it had one.
    pub fn close(&self, conn: ConnectionId, object: &ViewedObject) {
        let notify = {
            let mut inner = self.lock();
            let track = is_tracked(object);
            let (removed, empty) = match inner.by_connection.get_mut(&conn) {
                Some(views) => (views.remove(object), views.is_empty()),
                None => (None, false),
            };
            if empty {
                inner.by_connection.remove(&conn);
            }
            track && removed.is_some() && !is_viewed_locked(&inner, object)
        };
        if notify {
            self.notify_listeners();
        }
    }

    /// Forgets every View reported by `conn`.
    pub fn connection_closed(&self, conn: ConnectionId) {
        let notify = {
            let mut inner = self.lock();
            inner.active_at.remove(&conn);
            let Some(removed) = inner.by_connection.remove(&conn) else {
                return;
            };
            removed
                .keys()
                .any(|object| is_tracked(object) && !is_viewed_locked(&inner, object))
        };
        if notify {
            self.notify_listeners();
        }
    }

    /// When `conn` last saw activity in any View, on Steady's clock, if it has reported one.
    pub fn last_active(&self, conn: ConnectionId) -> Option<Timestamp> {
        self.lock().active_at.get(&conn).copied()
    }

    /// Whether any connected client currently has an open View of `object`.
    pub fn is_viewed(&self, object: &ViewedObject) -> bool {
        is_viewed_locked(&self.lock(), object)
    }

    /// Every Project currently viewed by at least one connected client.
    pub fn viewed_projects(&self) -> BTreeSet<ProjectId> {
        let inner = self.lock();
        inner
            .by_connection
            .values()
            .flat_map(|views| views.keys())
            .filter_map(|object| match object {
                ViewedObject::Project { project_id } => Some(project_id.clone()),
                _ => None,
            })
            .collect()
    }

    /// Every Thread currently viewed by at least one connected client.
    pub fn viewed_threads(&self) -> BTreeSet<ThreadId> {
        let inner = self.lock();
        inner
            .by_connection
            .values()
            .flat_map(|views| views.keys())
            .filter_map(|object| match object {
                ViewedObject::Thread { thread_id } => Some(thread_id.clone()),
                _ => None,
            })
            .collect()
    }

    /// Snapshot of all Projects and Threads currently viewed by at least one connected client.
    pub fn viewed_targets(&self) -> (BTreeSet<ProjectId>, BTreeSet<ThreadId>) {
        let inner = self.lock();
        let mut projects = BTreeSet::new();
        let mut threads = BTreeSet::new();
        for views in inner.by_connection.values() {
            for object in views.keys() {
                match object {
                    ViewedObject::Project { project_id } => {
                        projects.insert(project_id.clone());
                    }
                    ViewedObject::Thread { thread_id } => {
                        threads.insert(thread_id.clone());
                    }
                    _ => {}
                }
            }
        }
        (projects, threads)
    }

    /// Whether any connected client currently has a focused View of `object` (for withdrawing
    /// live notifications when the user looks at the object).
    pub fn is_focused(&self, object: &ViewedObject) -> bool {
        let inner = self.lock();
        inner
            .by_connection
            .values()
            .filter_map(|views| views.get(object))
            .any(|state| state.focused)
    }

    /// Whether any connected client currently has a focused View of `object` whose activity is
    /// within `window` of Steady time `now` (for suppressing notifications).
    pub fn is_focused_and_active(
        &self,
        object: &ViewedObject,
        now: Timestamp,
        window: Duration,
    ) -> bool {
        let inner = self.lock();
        inner
            .by_connection
            .values()
            .filter_map(|views| views.get(object))
            .any(|state| state.is_focused_and_active(now, window))
    }

    /// All currently open View states for `object`, across all connections.
    pub fn views_of(&self, object: &ViewedObject) -> Vec<ViewState> {
        let inner = self.lock();
        inner
            .by_connection
            .values()
            .filter_map(|views| views.get(object).copied())
            .collect()
    }

    fn notify_listeners(&self) {
        let listeners: Vec<ChangeListener> = self.lock().listeners.to_vec();
        for listener in listeners {
            listener();
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn is_tracked(object: &ViewedObject) -> bool {
    matches!(
        object,
        ViewedObject::Project { .. } | ViewedObject::Thread { .. }
    )
}

fn is_viewed_locked(inner: &Inner, object: &ViewedObject) -> bool {
    inner
        .by_connection
        .values()
        .any(|views| views.contains_key(object))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use stead_protocol::request::Page;

    use super::*;

    fn ts(secs: i64) -> Timestamp {
        Timestamp::from_unix_millis(secs * 1_000).unwrap()
    }

    #[test]
    fn tracks_open_views_across_connections_and_notifies_on_edges_only() {
        let tracker = Arc::new(ViewActivityTracker::new());
        let changes = Arc::new(AtomicUsize::new(0));
        let listener_tracker = Arc::clone(&tracker);
        let listener_changes = Arc::clone(&changes);
        tracker.on_change(move || {
            // Re-entering the tracker inside the listener proves no lock is held.
            let _ = listener_tracker.viewed_targets();
            listener_changes.fetch_add(1, Ordering::SeqCst);
        });

        let c1 = ConnectionId::for_test(1);
        let c2 = ConnectionId::for_test(2);
        let thread = ViewedObject::Thread {
            thread_id: ThreadId::new("t-1"),
        };
        let project = ViewedObject::Project {
            project_id: ProjectId::new("p-1"),
        };
        let page = ViewedObject::Page { page: Page::Usage };

        // Unsupported and Page views never trigger Project/Thread fetch-target notifications.
        tracker.report(c1, ViewedObject::Unsupported, true, ts(100), ts(100));
        assert!(!tracker.is_viewed(&ViewedObject::Unsupported));
        tracker.report(c1, page.clone(), true, ts(100), ts(100));
        assert!(tracker.is_viewed(&page));
        assert_eq!(changes.load(Ordering::SeqCst), 0);

        // First viewer of Thread and Project triggers notifications.
        tracker.report(c1, thread.clone(), false, ts(100), ts(100));
        tracker.report(c1, project.clone(), true, ts(100), ts(100));
        assert_eq!(changes.load(Ordering::SeqCst), 2);
        assert_eq!(
            tracker.viewed_threads(),
            BTreeSet::from([ThreadId::new("t-1")])
        );
        assert_eq!(
            tracker.viewed_projects(),
            BTreeSet::from([ProjectId::new("p-1")])
        );

        // Second viewer or repeated report on an already-viewed object does not fire again.
        tracker.report(c2, thread.clone(), true, ts(101), ts(101));
        tracker.report(c1, thread.clone(), true, ts(102), ts(102));
        assert_eq!(changes.load(Ordering::SeqCst), 2);

        // Closing one of two viewers keeps the Thread viewed.
        tracker.close(c1, &thread);
        assert!(tracker.is_viewed(&thread));
        assert_eq!(changes.load(Ordering::SeqCst), 2);

        // Disconnecting c1 closes its remaining Project View (last viewer).
        tracker.connection_closed(c1);
        assert!(!tracker.is_viewed(&project));
        assert!(!tracker.is_viewed(&page));
        assert!(tracker.is_viewed(&thread));
        assert_eq!(changes.load(Ordering::SeqCst), 3);

        // Disconnecting c2 closes the last Thread View.
        tracker.connection_closed(c2);
        assert!(!tracker.is_viewed(&thread));
        assert_eq!(changes.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn focus_and_activity_queries_handle_clock_skew_and_unchanged_input() {
        let tracker = ViewActivityTracker::new();
        let conn = ConnectionId::for_test(1);
        let thread = ViewedObject::Thread {
            thread_id: ThreadId::new("t-1"),
        };
        let window = Duration::from_secs(120);

        // Future-skewed first report is clamped to Steady's clock.
        tracker.report(conn, thread.clone(), true, ts(5_000), ts(1_000));
        assert_eq!(tracker.views_of(&thread)[0].active_at, ts(1_000));
        assert!(tracker.is_focused(&thread));
        assert!(tracker.is_focused_and_active(&thread, ts(1_120), window));
        assert!(!tracker.is_focused_and_active(&thread, ts(1_121), window));

        // Repeating the same last_input does not refresh active_at.
        tracker.report(conn, thread.clone(), true, ts(5_000), ts(1_200));
        assert_eq!(tracker.views_of(&thread)[0].active_at, ts(1_000));
        assert!(!tracker.is_focused_and_active(&thread, ts(1_200), window));

        // Advancing last_input refreshes active_at to Steady's clock (not the skewed client clock).
        tracker.report(conn, thread.clone(), true, ts(5_001), ts(1_200));
        assert_eq!(tracker.views_of(&thread)[0].active_at, ts(1_200));
        assert!(tracker.is_focused_and_active(&thread, ts(1_260), window));

        // Unfocused View never suppresses notifications, even with fresh input.
        tracker.report(conn, thread.clone(), false, ts(5_002), ts(1_260));
        assert!(!tracker.is_focused(&thread));
        assert!(!tracker.is_focused_and_active(&thread, ts(1_260), window));

        // Stale first report stays stale.
        let other = ViewedObject::Thread {
            thread_id: ThreadId::new("t-2"),
        };
        tracker.report(conn, other.clone(), true, ts(100), ts(1_260));
        assert!(!tracker.is_focused_and_active(&other, ts(1_260), window));
    }

    #[test]
    fn says_when_the_user_turns_to_a_view() {
        let tracker = ViewActivityTracker::new();
        let looks = Arc::new(Mutex::new(Vec::new()));
        tracker.on_look({
            let looks = Arc::clone(&looks);
            move |object| looks.lock().unwrap().push(object.clone())
        });
        let looked = || std::mem::take(&mut *looks.lock().unwrap()).len();
        let (c1, c2) = (ConnectionId::for_test(1), ConnectionId::for_test(2));
        let thread = ViewedObject::Thread {
            thread_id: ThreadId::new("t-1"),
        };

        // Opened in the background, then focused, although the last input was long ago.
        tracker.report(c1, thread.clone(), false, ts(100), ts(1_000));
        assert_eq!(looked(), 0);
        tracker.report(c1, thread.clone(), true, ts(100), ts(1_000));
        assert_eq!(looked(), 1);

        // Input after a while away counts, and what follows is the same look.
        tracker.report(c1, thread.clone(), true, ts(1_001), ts(1_001));
        assert_eq!(looked(), 1);
        tracker.report(c1, thread.clone(), true, ts(1_060), ts(1_060));
        assert_eq!(looked(), 0);
        tracker.report(c1, thread.clone(), true, ts(1_500), ts(1_500));
        assert_eq!(looked(), 1);

        // A focused View that somebody just opened counts. One that an idle client reports after a
        // reconnect doesn't.
        tracker.report(c2, thread.clone(), true, ts(1_500), ts(1_500));
        assert_eq!(looked(), 1);
        tracker.connection_closed(c2);
        tracker.report(c2, thread.clone(), true, ts(1_500), ts(2_000));
        assert_eq!(looked(), 0);
    }

    #[test]
    fn remembers_when_a_connection_was_last_active() {
        let tracker = ViewActivityTracker::new();
        let conn = ConnectionId::for_test(1);
        let thread = ViewedObject::Thread {
            thread_id: ThreadId::new("t-1"),
        };
        let page = ViewedObject::Page { page: Page::Usage };
        assert_eq!(tracker.last_active(conn), None);

        tracker.report(conn, thread.clone(), true, ts(100), ts(100));
        tracker.report(conn, page, true, ts(50), ts(110));
        assert_eq!(tracker.last_active(conn), Some(ts(100)));
        tracker.close(conn, &thread);
        assert_eq!(tracker.last_active(conn), Some(ts(100)));
        tracker.connection_closed(conn);
        assert_eq!(tracker.last_active(conn), None);
    }

    #[test]
    fn tracks_subagent_terminal_needs_you_and_settings_without_fetch_change_notifications() {
        use stead_protocol::terminal::TerminalId;
        use stead_protocol::thread_log::SubagentId;

        let tracker = Arc::new(ViewActivityTracker::new());
        let changes = Arc::new(AtomicUsize::new(0));
        let looks = Arc::new(Mutex::new(Vec::new()));
        tracker.on_change({
            let changes = Arc::clone(&changes);
            move || {
                changes.fetch_add(1, Ordering::SeqCst);
            }
        });
        tracker.on_look({
            let looks = Arc::clone(&looks);
            move |object| looks.lock().unwrap().push(object.clone())
        });

        let conn = ConnectionId::for_test(1);
        for object in [
            ViewedObject::Subagent {
                thread_id: ThreadId::new("t-1"),
                subagent_id: SubagentId::new("sub-1"),
            },
            ViewedObject::Terminal {
                terminal_id: TerminalId::new("trm-1"),
            },
            ViewedObject::NeedsYou,
            ViewedObject::Settings,
        ] {
            tracker.report(conn, object.clone(), false, ts(10), ts(10));
            assert!(tracker.is_viewed(&object));
            assert!(!tracker.is_focused(&object));
            tracker.report(conn, object.clone(), true, ts(11), ts(11));
            assert!(tracker.is_focused(&object));
            tracker.close(conn, &object);
            assert!(!tracker.is_viewed(&object));
        }
        assert_eq!(changes.load(Ordering::SeqCst), 0);
        assert_eq!(looks.lock().unwrap().len(), 4);
    }
}
