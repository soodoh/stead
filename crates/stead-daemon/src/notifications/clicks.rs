//! Passes each click on a notification to one client: of the connected local ones that
//! [take clicks](stead_protocol::notification::CLICKS_CAPABILITY), the one that the user gave input
//! to last. With none connected, the last click waits [for a while](KEEP_CLICK) for the next one.
//!
//! Only local clients count, because the click was made on this machine.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use stead_protocol::Timestamp;
use stead_protocol::notification::NotificationClicked;

use crate::connections::ConnectionId;
use crate::view_activity::ViewActivityTracker;

/// How long a click waits for a client to connect.
pub const KEEP_CLICK: Duration = Duration::from_secs(10 * 60);

/// Hands a click to a client's session, and returns whether that was still there to take it.
type Deliver = Box<dyn Fn(&NotificationClicked) -> bool + Send>;

#[derive(Default)]
struct Inner {
    clients: BTreeMap<ConnectionId, Deliver>,
    /// The last click that no client was there for, and when it was made.
    waiting: Option<(NotificationClicked, Timestamp)>,
}

/// Routes clicks to clients.
pub struct ClickRouter {
    view_activity: Arc<ViewActivityTracker>,
    inner: Mutex<Inner>,
}

impl ClickRouter {
    /// A router that asks `view_activity` which client the user gave input to last.
    pub fn new(view_activity: Arc<ViewActivityTracker>) -> Self {
        Self {
            view_activity,
            inner: Mutex::default(),
        }
    }

    /// The user clicked a notification at `now`.
    pub fn clicked(&self, click: NotificationClicked, now: Timestamp) {
        let mut inner = self.lock();
        let mut clients: Vec<ConnectionId> = inner.clients.keys().copied().collect();
        // Of two that say nothing about input, the one that connected last.
        clients.sort_by_key(|&client| (self.view_activity.last_active(client), client));
        let taken = clients
            .iter()
            .rev()
            .any(|client| (inner.clients[client])(&click));
        if !taken {
            inner.waiting = Some((click, now));
        }
    }

    /// A local client that takes clicks connected at `now`. It gets the click that waits for one, if
    /// that isn't too old, and later ones until the returned guard is dropped.
    pub fn connected(
        self: &Arc<Self>,
        client: ConnectionId,
        deliver: impl Fn(&NotificationClicked) -> bool + Send + 'static,
        now: Timestamp,
    ) -> ConnectedClient {
        let mut inner = self.lock();
        if let Some((click, at)) = inner.waiting.take() {
            let waited = now.unix_millis().saturating_sub(at.unix_millis());
            let is_fresh = u128::try_from(waited).unwrap_or(0) < KEEP_CLICK.as_millis();
            if is_fresh && !deliver(&click) {
                inner.waiting = Some((click, at));
            }
        }
        inner.clients.insert(client, Box::new(deliver));
        ConnectedClient {
            router: Arc::clone(self),
            client,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A client among those that a [`ClickRouter`] can pass a click to. Dropping it takes it out.
#[must_use = "the client gets no clicks once this is dropped"]
pub struct ConnectedClient {
    router: Arc<ClickRouter>,
    client: ConnectionId,
}

impl Drop for ConnectedClient {
    fn drop(&mut self) {
        self.router.lock().clients.remove(&self.client);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use stead_protocol::notification::NotificationObject;
    use stead_protocol::request::{Page, ViewedObject};
    use stead_protocol::thread_log::ThreadId;

    use super::*;

    fn at(secs: i64) -> Timestamp {
        Timestamp::from_unix_millis(secs * 1_000).unwrap()
    }

    fn click(id: &str) -> NotificationClicked {
        NotificationClicked {
            object: NotificationObject::Thread {
                thread_id: ThreadId::new(id),
            },
            needs_you_id: None,
            activation_token: Some(format!("token-{id}")),
        }
    }

    /// Clients that note the clicks they get.
    struct Clients {
        view_activity: Arc<ViewActivityTracker>,
        router: Arc<ClickRouter>,
        got: Arc<Mutex<Vec<(u64, NotificationClicked)>>>,
    }

    impl Clients {
        fn new() -> Self {
            let view_activity = Arc::new(ViewActivityTracker::new());
            Self {
                router: Arc::new(ClickRouter::new(Arc::clone(&view_activity))),
                view_activity,
                got: Arc::default(),
            }
        }

        fn connect(&self, id: u64, now: i64) -> ConnectedClient {
            self.connect_while(id, now, Arc::new(AtomicBool::new(true)))
        }

        /// A client whose session takes clicks only while `is_there` is set.
        fn connect_while(&self, id: u64, now: i64, is_there: Arc<AtomicBool>) -> ConnectedClient {
            let got = Arc::clone(&self.got);
            let deliver = move |click: &NotificationClicked| {
                let is_there = is_there.load(Ordering::SeqCst);
                if is_there {
                    got.lock().unwrap().push((id, click.clone()));
                }
                is_there
            };
            self.router
                .connected(ConnectionId::for_test(id), deliver, at(now))
        }

        fn input(&self, id: u64, now: i64) {
            let page = ViewedObject::Page { page: Page::Usage };
            self.view_activity
                .report(ConnectionId::for_test(id), page, true, at(now), at(now));
        }

        fn got(&self) -> Vec<(u64, NotificationClicked)> {
            std::mem::take(&mut *self.got.lock().unwrap())
        }
    }

    #[test]
    fn a_click_goes_to_the_client_with_the_latest_input() {
        let clients = Clients::new();
        let _first = clients.connect(1, 0);
        let second = clients.connect(2, 0);
        let _third = clients.connect(3, 0);
        clients.input(1, 10);
        clients.input(2, 20);
        clients.router.clicked(click("a"), at(30));
        assert_eq!(clients.got(), [(2, click("a"))]);

        clients.input(1, 40);
        clients.router.clicked(click("b"), at(50));
        assert_eq!(clients.got(), [(1, click("b"))]);

        // Input of a client that takes no clicks, or has gone, doesn't count.
        clients.input(9, 60);
        clients.input(2, 60);
        drop(second);
        clients.router.clicked(click("c"), at(70));
        assert_eq!(clients.got(), [(1, click("c"))]);
    }

    #[test]
    fn a_click_with_no_client_waits_ten_minutes_for_the_next_one() {
        let clients = Clients::new();
        clients.router.clicked(click("older"), at(0));
        clients.router.clicked(click("a"), at(100));
        let first = clients.connect(1, 100 + 599);
        assert_eq!(clients.got(), [(1, click("a"))]);
        // It is handed over once.
        drop(first);
        let second = clients.connect(2, 100 + 599);
        assert_eq!(clients.got(), []);

        drop(second);
        clients.router.clicked(click("b"), at(1_000));
        let _third = clients.connect(3, 1_000 + 600);
        assert_eq!(clients.got(), []);
        // Nor does it come later.
        let _fourth = clients.connect(4, 1_000);
        assert_eq!(clients.got(), []);
    }

    #[test]
    fn a_click_that_a_leaving_client_misses_goes_to_another() {
        let clients = Clients::new();
        let is_there = Arc::new(AtomicBool::new(false));
        let _leaving = clients.connect_while(1, 0, Arc::clone(&is_there));
        clients.input(1, 10);
        let other = clients.connect(2, 0);
        clients.router.clicked(click("a"), at(20));
        assert_eq!(clients.got(), [(2, click("a"))]);

        drop(other);
        clients.router.clicked(click("b"), at(30));
        let _leaving_too = clients.connect_while(3, 40, is_there);
        let _next = clients.connect(4, 50);
        assert_eq!(clients.got(), [(4, click("b"))]);
    }
}
