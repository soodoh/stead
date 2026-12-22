//! The client session core: a sans-IO state machine that `stead-client` (and any later
//! Rust client) wraps with a transport, a clock and reconnect.
//!
//! The session outlives every connection. Its owner tells it when a transport comes up
//! ([`connected`](ClientSession::connected)) and when it goes
//! ([`disconnected`](ClientSession::disconnected)), feeds it every frame the server sends
//! ([`handle_frame`](ClientSession::handle_frame)), and after each call drains
//! [`poll_output`](ClientSession::poll_output): frames to send, a close, and
//! [`ClientEvent`]s for the app. The session never touches a socket or a clock.
//!
//! It runs the client side of the [handshake](crate::handshake): it answers the server's
//! `server_hello` with its `hello`, and the connection is open once `welcome` arrives.
//!
//! It tracks requests. [`request`](ClientSession::request) and
//! [`subscribe_thread_log`](ClientSession::subscribe_thread_log) work whether or not a
//! connection is open: what they send waits for the next one. Every request stays tracked
//! until it is answered, so when a connection drops the session re-sends every unanswered
//! request on the next connection, under that connection's own request ids. A mutating
//! request keeps its `client_request_id`, so the server applies it once.
//!
//! It keeps each subscription's stream state. For a Thread log subscription that is the
//! [items](crate::thread_log::Items) folded so far and the cursor committed with them: a
//! snapshot's chunks are kept aside until its end frame, and each entry is folded in and its
//! cursor committed together. On every new connection the session subscribes again from the
//! last committed cursor, so the server resumes from there or sends a snapshot.

use std::collections::{BTreeMap, HashMap, VecDeque};

use serde::Serialize;

use crate::codec::Frame;
use crate::handshake::{
    Auth, Build, Capabilities, ClientKind, Hello, PROTOCOL_MAJOR, RejectReason,
};
use crate::request::{Outcome, Request, RequestBody, RequestError, Response, ResponseBody};
use crate::stream::{
    Cursor, Stream, SubscriptionId, ThreadLogEntry, ThreadLogSnapshotChunk, ThreadLogSnapshotEnd,
};
use crate::thread_log::{Entry, Item, Items, ThreadId, fold};
use crate::{ControlFrame, Ulid, UuidV7};

/// What the client says about itself in every `hello`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientConfig {
    /// The protocol major the client speaks: [`PROTOCOL_MAJOR`], unless a test plays a
    /// client of another major.
    pub protocol_major: u32,
    /// The client's build.
    pub build: Build,
    /// The client's capability flags.
    pub capabilities: Capabilities,
    /// What kind of client this is.
    pub client_kind: ClientKind,
    /// How the client proves who it is.
    pub auth: Auth,
}

impl ClientConfig {
    /// A client of this build and kind, speaking [`PROTOCOL_MAJOR`] with no capability
    /// flags, that authenticates as `local`: the Unix socket or the SSH bridge.
    pub fn local(build: Build, client_kind: ClientKind) -> Self {
        Self {
            protocol_major: PROTOCOL_MAJOR,
            build,
            capabilities: Capabilities::new(),
            client_kind,
            auth: Auth::Local,
        }
    }

    fn hello(&self) -> Hello {
        Hello {
            protocol_major: self.protocol_major,
            build: self.build.clone(),
            capabilities: self.capabilities.clone(),
            client_kind: self.client_kind,
            auth: self.auth.clone(),
        }
    }
}

/// The session's id for a request made through [`ClientSession::request`], which every
/// [`ClientEvent::Response`] for it carries. Unlike a request's wire `id`, it stays the
/// same when the request is re-sent on a new connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct RequestId(pub u64);

/// Something the app should know about, in the order it happened.
///
/// It is the client's one stream of state events, which the conformance fixtures assert
/// on. Later work adds events, so matches outside this crate need a wildcard arm.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ClientEvent {
    /// The server welcomed the client, and the connection is open. Subscriptions resume and
    /// unanswered requests are re-sent from here.
    Connected {
        /// The Environment the server belongs to.
        environment_id: Ulid,
    },
    /// The open connection dropped. The client reconnects; nothing is lost.
    Disconnected,
    /// The server refused the client's `hello`. The session stops: it sends nothing more,
    /// and its owner should not reconnect.
    Rejected {
        /// Why the server refused it.
        reason: RejectReason,
    },
    /// The server answered a request made through [`ClientSession::request`].
    Response {
        /// The request.
        request_id: RequestId,
        /// The result, or why there is none. On the wire it is a `result` or an `error`
        /// field.
        #[serde(flatten)]
        outcome: Outcome,
    },
    /// The server accepted a subscription, on this connection. Its stream follows.
    Subscribed {
        /// The subscription.
        subscription_id: SubscriptionId,
    },
    /// The server refused a subscription. The session forgets it.
    SubscribeFailed {
        /// The subscription.
        subscription_id: SubscriptionId,
        /// Why the server refused it.
        error: RequestError,
    },
    /// A subscription has ended.
    Unsubscribed {
        /// The subscription.
        subscription_id: SubscriptionId,
    },
    /// The server refused an `unsubscribe`, for example for an id that wasn't open.
    UnsubscribeFailed {
        /// The subscription id the `unsubscribe` named.
        subscription_id: SubscriptionId,
        /// Why the server refused it.
        error: RequestError,
    },
    /// A Thread log subscription's items were replaced by a whole snapshot, whose cursor
    /// is now committed.
    ThreadLogSnapshot {
        /// The subscription.
        subscription_id: SubscriptionId,
        /// The snapshot's cursor.
        cursor: Cursor,
        /// The snapshot's items, which the subscription now holds.
        items: Items,
    },
    /// A Thread log entry was folded into a subscription's items, and its cursor committed.
    ThreadLogEntry {
        /// The subscription.
        subscription_id: SubscriptionId,
        /// The entry's cursor.
        cursor: Cursor,
        /// The entry, for an app that needs to know what changed and in which order. The
        /// subscription's items may already hold later entries. It isn't serialized.
        #[serde(skip)]
        entry: Box<Entry>,
    },
}

/// Something the session's owner must do, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    /// Send this frame to the server.
    Send(Frame),
    /// Close the connection, after sending every frame before this one.
    Close,
    /// Tell the app.
    Event(ClientEvent),
}

/// Where the current connection is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// No transport is up.
    Disconnected,
    /// A transport is up, and the server hasn't sent its `server_hello` yet.
    AwaitingServerHello,
    /// The client sent its `hello` to the server of this Environment, and waits for
    /// `welcome`.
    AwaitingWelcome(Ulid),
    /// The handshake succeeded.
    Open,
    /// The server refused the client. The session does nothing more.
    Rejected,
}

/// A request made through [`ClientSession::request`], kept until it is answered.
#[derive(Debug)]
struct TrackedRequest {
    client_request_id: Option<UuidV7>,
    body: RequestBody,
}

/// A Thread log subscription the app holds.
#[derive(Debug)]
struct ThreadLogSubscription {
    thread_id: ThreadId,
    /// The cursor committed with `items`, which the subscription resumes from.
    committed: Option<Cursor>,
    items: Items,
    /// The chunks of a snapshot whose end hasn't arrived yet.
    snapshot: Option<Vec<Item>>,
}

/// What a request sent on the current connection was for.
#[derive(Clone, Copy, Debug)]
enum InFlight {
    Request(RequestId),
    Subscribe(SubscriptionId),
    Unsubscribe(SubscriptionId),
}

/// The client session, which outlives every connection.
#[derive(Debug)]
pub struct ClientSession {
    config: ClientConfig,
    state: State,
    outputs: VecDeque<Output>,
    next_request_id: u64,
    requests: BTreeMap<RequestId, TrackedRequest>,
    subscriptions: BTreeMap<SubscriptionId, ThreadLogSubscription>,
    /// Subscription ids whose `unsubscribe` hasn't been answered, which aren't reused until
    /// it is, so a late frame for the old subscription can't land in a new one.
    closing: BTreeMap<SubscriptionId, usize>,
    /// The wire id of the next request on the current connection.
    next_wire_id: u64,
    in_flight: HashMap<u64, InFlight>,
}

impl ClientSession {
    /// A session with no connection, no requests and no subscriptions.
    pub fn new(config: ClientConfig) -> Self {
        Self {
            config,
            state: State::Disconnected,
            outputs: VecDeque::new(),
            next_request_id: 1,
            requests: BTreeMap::new(),
            subscriptions: BTreeMap::new(),
            closing: BTreeMap::new(),
            next_wire_id: 1,
            in_flight: HashMap::new(),
        }
    }

    /// A new transport is up. The server speaks first, so the session waits for its
    /// `server_hello`. A call while a transport is already up first treats that one as
    /// dropped.
    pub fn connected(&mut self) {
        if self.state == State::Rejected {
            return;
        }
        if self.state != State::Disconnected {
            self.disconnected();
        }
        self.state = State::AwaitingServerHello;
    }

    /// The transport dropped, or its owner closed it. Every request in flight on it stays
    /// tracked and is re-sent on the next connection, and every subscription resumes from
    /// its committed cursor.
    pub fn disconnected(&mut self) {
        match self.state {
            State::Disconnected | State::Rejected => return,
            State::Open => self.event(ClientEvent::Disconnected),
            State::AwaitingServerHello | State::AwaitingWelcome(_) => {}
        }
        self.state = State::Disconnected;
        self.next_wire_id = 1;
        self.in_flight.clear();
        // Frames not yet sent belonged to the old connection; what they asked for is
        // re-sent on the next one. Events still stand.
        self.outputs
            .retain(|output| matches!(output, Output::Event(_)));
        // Subscriptions don't outlive the connection on the server, so neither does an
        // unsubscribe's wait.
        for subscription_id in std::mem::take(&mut self.closing).into_keys() {
            self.event(ClientEvent::Unsubscribed { subscription_id });
        }
        for subscription in self.subscriptions.values_mut() {
            subscription.snapshot = None;
        }
    }

    /// Handles one frame from the server.
    pub fn handle_frame(&mut self, frame: Frame) {
        let Frame::Control(frame) = frame else {
            // No M1 stream carries binary frames.
            return;
        };
        match (self.state, frame) {
            (State::AwaitingServerHello, ControlFrame::ServerHello(server_hello)) => {
                self.send(ControlFrame::Hello(self.config.hello()));
                self.state = State::AwaitingWelcome(server_hello.environment_id);
            }
            (State::AwaitingWelcome(environment_id), ControlFrame::Welcome {}) => {
                self.open(environment_id);
            }
            (State::AwaitingWelcome(_), ControlFrame::Rejected { reason }) => {
                self.state = State::Rejected;
                self.event(ClientEvent::Rejected { reason });
                self.outputs.push_back(Output::Close);
            }
            (State::Open, ControlFrame::Response(response)) => self.handle_response(response),
            (State::Open, ControlFrame::ThreadLogSnapshotChunk(chunk)) => {
                self.handle_snapshot_chunk(chunk);
            }
            (State::Open, ControlFrame::ThreadLogSnapshotEnd(end)) => self.handle_snapshot_end(end),
            (State::Open, ControlFrame::ThreadLogEntry(entry)) => self.handle_entry(*entry),
            // The server is closing the connection, and the transport will drop.
            (_, ControlFrame::ProtocolError { .. }) => {}
            // Anything else breaks the protocol, or belongs to a subscription the app has
            // left; either way there is nothing to apply.
            _ => {}
        }
    }

    /// Sends `body`, now if the connection is open or else once it is, and keeps it until
    /// the server answers it with a [`ClientEvent::Response`].
    ///
    /// A mutating request needs a `client_request_id`, which it keeps when it is re-sent:
    /// the caller draws a fresh UUIDv7 for each request. Without one the server refuses it.
    /// Subscriptions go through [`subscribe_thread_log`](Self::subscribe_thread_log), not
    /// through here.
    pub fn request(&mut self, body: RequestBody, client_request_id: Option<UuidV7>) -> RequestId {
        let request_id = RequestId(self.next_request_id);
        self.next_request_id += 1;
        let request = TrackedRequest {
            client_request_id,
            body,
        };
        if self.state == State::Open {
            self.send_request(request_id, &request);
        }
        self.requests.insert(request_id, request);
        request_id
    }

    /// Subscribes to the log of `thread_id` under the lowest subscription id that is free,
    /// now if the connection is open or else once it is. It resumes from `cursor` when the
    /// caller has one, and starts with a snapshot otherwise.
    pub fn subscribe_thread_log(
        &mut self,
        thread_id: ThreadId,
        cursor: Option<Cursor>,
    ) -> SubscriptionId {
        let subscription_id = (1..)
            .find(|id| !self.subscriptions.contains_key(id) && !self.closing.contains_key(id))
            .expect("fewer than 2^32 subscriptions are open");
        self.subscriptions.insert(
            subscription_id,
            ThreadLogSubscription {
                thread_id,
                committed: cursor,
                items: Items::new(),
                snapshot: None,
            },
        );
        if self.state == State::Open {
            self.send_subscribe(subscription_id);
        }
        subscription_id
    }

    /// Ends a subscription. The session forgets it at once and delivers nothing more for
    /// it. If the connection is open, it asks the server to end it too, and reports the
    /// answer; otherwise there is nothing to end, and it reports
    /// [`ClientEvent::Unsubscribed`] straight away.
    pub fn unsubscribe(&mut self, subscription_id: SubscriptionId) {
        self.subscriptions.remove(&subscription_id);
        if self.state != State::Open {
            return self.event(ClientEvent::Unsubscribed { subscription_id });
        }
        *self.closing.entry(subscription_id).or_default() += 1;
        let body = RequestBody::Unsubscribe { subscription_id };
        self.send_wire(InFlight::Unsubscribe(subscription_id), None, body);
    }

    /// The items a Thread log subscription holds, and the cursor committed with them, or
    /// `None` when no such subscription is open. The cursor is `None` until the first
    /// snapshot or entry when the subscription started without one.
    pub fn thread_log(&self, subscription_id: SubscriptionId) -> Option<(Option<Cursor>, &Items)> {
        let subscription = self.subscriptions.get(&subscription_id)?;
        Some((subscription.committed, &subscription.items))
    }

    /// Whether the handshake has succeeded and the connection hasn't dropped since.
    pub fn is_open(&self) -> bool {
        self.state == State::Open
    }

    /// Whether the server refused the client, so its owner should stop reconnecting.
    pub fn is_rejected(&self) -> bool {
        self.state == State::Rejected
    }

    /// The next thing the owner must do, or `None` until the session is fed more input.
    pub fn poll_output(&mut self) -> Option<Output> {
        self.outputs.pop_front()
    }

    /// The handshake succeeded: subscriptions resume, then unanswered requests are re-sent.
    fn open(&mut self, environment_id: Ulid) {
        self.state = State::Open;
        self.event(ClientEvent::Connected { environment_id });
        let subscriptions: Vec<SubscriptionId> = self.subscriptions.keys().copied().collect();
        for subscription_id in subscriptions {
            self.send_subscribe(subscription_id);
        }
        let requests = std::mem::take(&mut self.requests);
        for (request_id, request) in &requests {
            self.send_request(*request_id, request);
        }
        self.requests = requests;
    }

    fn handle_response(&mut self, response: Response) {
        let Some(in_flight) = self.in_flight.remove(&response.id) else {
            return;
        };
        match in_flight {
            InFlight::Request(request_id) => {
                self.requests.remove(&request_id);
                self.event(ClientEvent::Response {
                    request_id,
                    outcome: response.outcome,
                });
            }
            InFlight::Subscribe(subscription_id) => match response.outcome {
                Outcome::Result(ResponseBody::Subscribed) => {
                    if self.subscriptions.contains_key(&subscription_id) {
                        self.event(ClientEvent::Subscribed { subscription_id });
                    }
                }
                Outcome::Error(error) => {
                    if self.subscriptions.remove(&subscription_id).is_some() {
                        self.event(ClientEvent::SubscribeFailed {
                            subscription_id,
                            error,
                        });
                    }
                }
                Outcome::Result(_) => {}
            },
            InFlight::Unsubscribe(subscription_id) => {
                if let Some(waiting) = self.closing.get_mut(&subscription_id) {
                    *waiting -= 1;
                    if *waiting == 0 {
                        self.closing.remove(&subscription_id);
                    }
                }
                match response.outcome {
                    Outcome::Error(error) => self.event(ClientEvent::UnsubscribeFailed {
                        subscription_id,
                        error,
                    }),
                    Outcome::Result(_) => {
                        self.event(ClientEvent::Unsubscribed { subscription_id });
                    }
                }
            }
        }
    }

    fn handle_snapshot_chunk(&mut self, chunk: ThreadLogSnapshotChunk) {
        if let Some(subscription) = self.subscriptions.get_mut(&chunk.subscription_id) {
            subscription
                .snapshot
                .get_or_insert_with(Vec::new)
                .extend(chunk.items);
        }
    }

    fn handle_snapshot_end(&mut self, end: ThreadLogSnapshotEnd) {
        let Some(subscription) = self.subscriptions.get_mut(&end.subscription_id) else {
            return;
        };
        let items: Items = subscription
            .snapshot
            .take()
            .unwrap_or_default()
            .into_iter()
            .collect();
        subscription.items = items.clone();
        subscription.committed = Some(end.cursor);
        self.event(ClientEvent::ThreadLogSnapshot {
            subscription_id: end.subscription_id,
            cursor: end.cursor,
            items,
        });
    }

    fn handle_entry(&mut self, entry: ThreadLogEntry) {
        let Some(subscription) = self.subscriptions.get_mut(&entry.subscription_id) else {
            return;
        };
        // An entry the subscription already holds changes nothing.
        if subscription.committed.is_some_and(|committed| {
            committed.epoch == entry.cursor.epoch && committed.seq >= entry.cursor.seq
        }) {
            return;
        }
        subscription.items = fold(std::mem::take(&mut subscription.items), &entry.entry);
        subscription.committed = Some(entry.cursor);
        self.event(ClientEvent::ThreadLogEntry {
            subscription_id: entry.subscription_id,
            cursor: entry.cursor,
            entry: Box::new(entry.entry),
        });
    }

    fn send_subscribe(&mut self, subscription_id: SubscriptionId) {
        let subscription = &self.subscriptions[&subscription_id];
        let body = RequestBody::Subscribe {
            subscription_id,
            stream: Stream::ThreadLog {
                thread_id: subscription.thread_id.clone(),
                cursor: subscription.committed,
            },
        };
        self.send_wire(InFlight::Subscribe(subscription_id), None, body);
    }

    fn send_request(&mut self, request_id: RequestId, request: &TrackedRequest) {
        self.send_wire(
            InFlight::Request(request_id),
            request.client_request_id,
            request.body.clone(),
        );
    }

    fn send_wire(
        &mut self,
        in_flight: InFlight,
        client_request_id: Option<UuidV7>,
        body: RequestBody,
    ) {
        let id = self.next_wire_id;
        self.next_wire_id += 1;
        self.in_flight.insert(id, in_flight);
        self.send(ControlFrame::Request(Request {
            id,
            client_request_id,
            body,
        }));
    }

    fn send(&mut self, frame: ControlFrame) {
        self.outputs.push_back(Output::Send(Frame::Control(frame)));
    }

    fn event(&mut self, event: ClientEvent) {
        self.outputs.push_back(Output::Event(event));
    }
}
