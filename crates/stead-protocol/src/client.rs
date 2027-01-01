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
//! It tracks requests. [`request`](ClientSession::request),
//! [`subscribe_thread_log`](ClientSession::subscribe_thread_log),
//! [`subscribe_environment_index`](ClientSession::subscribe_environment_index) and
//! [`attach_terminal`](ClientSession::attach_terminal) work whether or not a connection is
//! open: what they send waits for the next one. Every request stays tracked until it is
//! answered, so when a connection drops the session re-sends every unanswered request on the
//! next connection, under that connection's own request ids. A mutating
//! request keeps its `client_request_id`, so the server applies it once.
//!
//! It keeps each subscription's stream state. For a Thread log subscription that is the
//! [items](crate::thread_log::Items) folded so far and the cursor committed with them: a
//! snapshot's chunks are kept aside until its end frame, and each entry is folded in and
//! its cursor committed together. A subscription to a
//! [tail window](crate::stream#tail-windows) holds only the last items, until
//! [`load_older`](ClientSession::load_older) puts the ones before them in front. For an
//! Environment index subscription it is the
//! [records](crate::environment_index::IndexRecords), kept up to date the same way. On
//! every new connection the session subscribes again from the last committed cursor, so
//! the server resumes from there or sends a snapshot.
//!
//! A Terminal has no cursor. [`attach_terminal`](ClientSession::attach_terminal) attaches a
//! View, and every new connection attaches it again, with the size it last had, for a fresh
//! snapshot. The session keeps a snapshot's bytes aside until all have arrived, then hands
//! them to the app, which keeps the mirror. [Input](ClientSession::terminal_input) is never
//! re-sent: typing into a Terminal that isn't there does nothing.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

use serde::{Serialize, Serializer};

use crate::codec::{Frame, MAX_FRAME_LEN, MAX_STREAM_BYTES, json_exceeds};
use crate::environment_index::{IndexChange, IndexRecord, IndexRecords};
use crate::handshake::{
    Auth, Build, Capabilities, ClientKind, DeviceSigner, Hello, PROTOCOL_MAJOR, PairAuth,
    RejectReason, ServerHello, device_auth_challenge, pair_auth_challenge,
};
use crate::notification::NotificationClicked;
use crate::pairing::{DeviceName, PairingCode};
use crate::request::{
    ErrorCode, MAX_ATTACHMENT_LEN, Outcome, Request, RequestBody, RequestError, Response,
    ResponseBody,
};
use crate::stream::{
    Cursor, EnvironmentIndexChange, EnvironmentIndexSnapshotChunk, EnvironmentIndexSnapshotEnd,
    Stream, SubscriptionId, TerminalResync, ThreadLogEntry, ThreadLogSnapshotChunk,
    ThreadLogSnapshotEnd,
};
use crate::terminal::{
    NewTabPosition, TerminalId, TerminalInputFile, TerminalOpen, TerminalOpenPlacement,
    TerminalSize,
};
use crate::thread_log::{ContentRef, Entry, Item, Items, ThreadId, fold};
use crate::{CloseReason, ControlFrame, Ulid, UuidV7};

/// How a [`ClientSession`] proves who it is in every `hello`.
#[derive(Clone, Debug)]
pub enum ClientAuth {
    /// For the Unix socket and SSH: the listener has already checked the peer's uid, so
    /// the client proves nothing more. It isn't allowed over `/ws`.
    Local,
    /// A paired Device that proves its Ed25519 key by signing each connection's fresh
    /// [`device_auth_challenge`].
    Device {
        /// The Device's id, assigned when it paired with this Environment.
        device_id: Ulid,
        /// Signs each connection's challenge with this Device's Ed25519 key.
        signer: Arc<dyn DeviceSigner>,
    },
    /// A new Device that [pairs](crate::pairing) with a one-time code. Once it has, the session
    /// authenticates as that Device on every later connection, as [`ClientAuth::Device`] does.
    ///
    /// If the connection drops after Steady has used up the code but before its `welcome` arrives,
    /// the next one is refused with [`RejectReason::PairingCodeInvalid`]. The user then needs a new
    /// code, and can revoke the Device that Steady registered.
    Pair {
        /// The code, such as from a [`PairingLink`](crate::pairing::PairingLink).
        code: PairingCode,
        /// What to call the new Device.
        device_name: DeviceName,
        /// Signs each connection's challenge with the new Device's Ed25519 key, whose public key
        /// it registers.
        signer: Arc<dyn DeviceSigner>,
    },
}

/// What the client says about itself in every `hello`.
#[derive(Clone, Debug)]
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
    pub auth: ClientAuth,
    /// When set, the client rejects any connection whose `server_hello` carries another
    /// Environment id, closing before sending `hello`.
    pub pinned_environment_id: Option<Ulid>,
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
            auth: ClientAuth::Local,
            pinned_environment_id: None,
        }
    }

    /// A client of this build and kind, speaking [`PROTOCOL_MAJOR`] with no capability
    /// flags, that authenticates as a paired Device using `signer`.
    pub fn device(
        build: Build,
        client_kind: ClientKind,
        device_id: Ulid,
        signer: impl DeviceSigner + 'static,
    ) -> Self {
        Self {
            protocol_major: PROTOCOL_MAJOR,
            build,
            capabilities: Capabilities::new(),
            client_kind,
            auth: ClientAuth::Device {
                device_id,
                signer: Arc::new(signer),
            },
            pinned_environment_id: None,
        }
    }

    /// A client of this build and kind, speaking [`PROTOCOL_MAJOR`] with no capability flags, that
    /// [pairs](crate::pairing) as a new Device with `code`, and then goes on as that Device.
    /// [`ClientEvent::Paired`] tells the Device's id, for the app to keep.
    ///
    /// When the code came in a [`PairingLink`](crate::pairing::PairingLink), also
    /// [pin](Self::with_pinned_environment_id) the link's Environment id, so that no other server
    /// gets the code.
    pub fn pair(
        build: Build,
        client_kind: ClientKind,
        code: PairingCode,
        device_name: DeviceName,
        signer: impl DeviceSigner + 'static,
    ) -> Self {
        Self {
            protocol_major: PROTOCOL_MAJOR,
            build,
            capabilities: Capabilities::new(),
            client_kind,
            auth: ClientAuth::Pair {
                code,
                device_name,
                signer: Arc::new(signer),
            },
            pinned_environment_id: None,
        }
    }

    /// Pins the Environment id this client expects in every `server_hello`.
    #[must_use]
    pub fn with_pinned_environment_id(mut self, environment_id: Ulid) -> Self {
        self.pinned_environment_id = Some(environment_id);
        self
    }

    /// The answer to `server_hello`. `paired_as` is the Device that the session has paired as.
    fn hello(
        &self,
        server_hello: &ServerHello,
        auth: &ClientAuth,
        paired_as: Option<Ulid>,
    ) -> Hello {
        let ServerHello {
            environment_id,
            nonce,
            ..
        } = server_hello;
        let as_device = |device_id, signer: &Arc<dyn DeviceSigner>| Auth::Device {
            device_id,
            signature: signer.sign(&device_auth_challenge(*environment_id, nonce, device_id)),
        };
        let auth = match auth {
            ClientAuth::Local => Auth::Local,
            ClientAuth::Device { device_id, signer } => as_device(*device_id, signer),
            ClientAuth::Pair {
                code,
                device_name,
                signer,
            } => match paired_as {
                Some(device_id) => as_device(device_id, signer),
                None => {
                    let public_key = signer.public_key();
                    let challenge =
                        pair_auth_challenge(*environment_id, nonce, code, &public_key, device_name);
                    Auth::Pair(Box::new(PairAuth {
                        code: code.clone(),
                        public_key,
                        device_name: device_name.clone(),
                        signature: signer.sign(&challenge),
                    }))
                }
            },
        };
        Hello {
            protocol_major: self.protocol_major,
            build: self.build.clone(),
            capabilities: self.capabilities.clone(),
            client_kind: self.client_kind,
            auth,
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
    /// Steady registered the client as a new Device, because it asked to pair. The app keeps the
    /// id: with it and the same key, a later session authenticates as [`ClientAuth::Device`].
    /// [`ClientEvent::Connected`] follows.
    Paired {
        /// The new Device's id.
        device_id: Ulid,
    },
    /// The server welcomed the client, and the connection is open. Subscriptions resume and
    /// unanswered requests are re-sent from here.
    Connected {
        /// The Environment the server belongs to.
        environment_id: Ulid,
    },
    /// The open connection dropped. The client reconnects; nothing is lost.
    Disconnected,
    /// Steady sent a [`ControlFrame::Close`] before closing the connection.
    ///
    /// Unlike [`ClientEvent::Rejected`], the session does not stop: [`ClientEvent::Disconnected`]
    /// follows when the transport closes (if the connection was open), and the client can still
    /// reconnect if Steady starts again.
    Closed {
        /// Why Steady closed the connection.
        reason: CloseReason,
    },
    /// The server refused the client's `hello`. The session stops: it sends nothing more,
    /// and its owner should not reconnect.
    Rejected {
        /// Why the server refused it.
        reason: RejectReason,
    },
    /// The transport can't reach a server, and trying again wouldn't help. The session stops, as
    /// it does when it is rejected.
    Unreachable {
        /// Why, and what the user can do about it, in words for them.
        reason: String,
    },
    /// The server answered a request made through [`ClientSession::request`], or the session
    /// refused it locally because its encoded frame would exceed
    /// [`MAX_FRAME_LEN`](crate::codec::MAX_FRAME_LEN).
    Response {
        /// The request.
        request_id: RequestId,
        /// The result, or why there is none. On the wire it is a `result` or an `error`
        /// field.
        #[serde(flatten)]
        outcome: Outcome,
    },
    /// The server accepted a Thread log or Environment index subscription, on this connection.
    /// Its stream follows.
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
    /// Older items that [`ClientSession::load_older`] asked for were put before the ones the
    /// subscription holds.
    ThreadLogPage {
        /// The subscription.
        subscription_id: SubscriptionId,
        /// The older items, in order.
        items: Items,
        /// Whether the log has items before these.
        has_older: bool,
    },
    /// The server refused to load older items for a subscription.
    ThreadLogPageFailed {
        /// The subscription.
        subscription_id: SubscriptionId,
        /// Why the server refused it.
        error: RequestError,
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
    /// An Environment index subscription's records were replaced by a whole snapshot, whose
    /// cursor is now committed.
    EnvironmentIndexSnapshot {
        /// The subscription.
        subscription_id: SubscriptionId,
        /// The snapshot's cursor.
        cursor: Cursor,
        /// The snapshot's records, which the subscription now holds.
        records: IndexRecords,
    },
    /// A change was applied to an Environment index subscription's records, and its cursor
    /// committed.
    EnvironmentIndexChange {
        /// The subscription.
        subscription_id: SubscriptionId,
        /// The change's cursor.
        cursor: Cursor,
        /// The change. The subscription's records may already hold later ones.
        change: IndexChange,
    },
    /// A View was attached to its Terminal, on this connection. The app builds a new mirror of
    /// this size from the snapshot, in place of any it has.
    TerminalAttached {
        /// The subscription.
        subscription_id: SubscriptionId,
        /// The Terminal's size, which isn't always the View's.
        size: TerminalSize,
        /// The whole snapshot, for `stead-vt`. It serializes as lowercase hex.
        #[serde(serialize_with = "hex")]
        snapshot: Vec<u8>,
    },
    /// An attached Terminal's size changed, or the client read too slowly and the server dropped
    /// some of its output. The app replaces its mirror with a new one of this size, built from
    /// the snapshot.
    TerminalResync {
        /// The subscription.
        subscription_id: SubscriptionId,
        /// The Terminal's size, which isn't always the View's.
        size: TerminalSize,
        /// The whole snapshot, for `stead-vt`. It serializes as lowercase hex.
        #[serde(serialize_with = "hex")]
        snapshot: Vec<u8>,
    },
    /// The user clicked a notification, and the app is to show what it was about. It comes only to
    /// a client with the [`CLICKS_CAPABILITY`](crate::notification::CLICKS_CAPABILITY).
    NotificationClicked {
        /// What was clicked.
        #[serde(flatten)]
        click: NotificationClicked,
    },
    /// An attached Terminal's live output, which the app feeds to its mirror.
    TerminalOutput {
        /// The subscription.
        subscription_id: SubscriptionId,
        /// The output. It serializes as lowercase hex.
        #[serde(serialize_with = "hex")]
        bytes: Vec<u8>,
    },
}

/// Serializes bytes as lowercase hex, since they need not be UTF-8.
fn hex<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    let digits: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    serializer.serialize_str(&digits)
}

/// Something the session's owner must do, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    /// Send this frame to the server.
    Send(Frame),
    /// Close the connection, after sending every frame before this one.
    Close,
    /// The server's `server_hello` carried another Environment id than the pinned one. No
    /// `hello` was sent, and [`Output::Close`] follows so the owner can close this transport
    /// and either fail over to another Route or stop the session with
    /// [`ClientSession::unreachable`].
    EnvironmentMismatch {
        /// The pinned Environment id the client expected.
        expected: Ulid,
        /// The Environment id the server sent in `server_hello`.
        actual: Ulid,
    },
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
    /// The server refused the client, or can't be reached. The session does nothing more.
    Stopped,
}

/// A request made through [`ClientSession::request`], kept until it is answered.
#[derive(Debug)]
struct TrackedRequest {
    client_request_id: Option<UuidV7>,
    body: RequestBody,
}

/// A subscription the app holds.
#[derive(Debug)]
enum Subscription {
    Resumable(ResumableSubscription),
    Terminal(TerminalSubscription),
}

/// A View the app has attached to a Terminal.
#[derive(Debug)]
struct TerminalSubscription {
    terminal_id: TerminalId,
    /// The View's size, which each new connection attaches it with.
    size: TerminalSize,
    state: TerminalState,
}

/// Where a View of a Terminal is on the current connection.
#[derive(Debug)]
enum TerminalState {
    /// The server hasn't attached it yet.
    Detached,
    /// A snapshot is arriving.
    Snapshot(ArrivingSnapshot),
    /// It has its snapshot, so what arrives is live output.
    Live,
}

/// A Terminal's snapshot whose bytes haven't all arrived.
#[derive(Debug)]
struct ArrivingSnapshot {
    cause: SnapshotCause,
    size: TerminalSize,
    len: u64,
    bytes: Vec<u8>,
}

/// Why the server sent a Terminal's snapshot.
#[derive(Clone, Copy, Debug)]
enum SnapshotCause {
    Attach,
    Resync,
}

/// A subscription the app holds to a stream that resumes from a cursor.
#[derive(Debug)]
struct ResumableSubscription {
    /// The cursor committed with the stream's state, which the subscription resumes from.
    committed: Option<Cursor>,
    stream: StreamState,
}

impl ResumableSubscription {
    /// Whether the state already includes the event at `cursor`.
    fn holds(&self, cursor: &Cursor) -> bool {
        self.committed
            .is_some_and(|committed| committed.epoch == cursor.epoch && committed.seq >= cursor.seq)
    }
}

/// What a resumable subscription holds of its stream. Each `snapshot` is the chunks of a
/// snapshot whose end hasn't arrived yet.
#[derive(Debug)]
enum StreamState {
    ThreadLog(ThreadLogState),
    EnvironmentIndex {
        records: IndexRecords,
        snapshot: Vec<IndexRecord>,
    },
}

/// What a Thread log subscription holds.
#[derive(Debug)]
struct ThreadLogState {
    thread_id: ThreadId,
    /// How many of the last items a snapshot holds, or `None` for all of them.
    tail: Option<u32>,
    items: Items,
    snapshot: Vec<Item>,
    /// The load of older items that hasn't been answered.
    page: Option<PageLoad>,
}

/// A load of the items before the oldest that a subscription holds.
#[derive(Debug)]
struct PageLoad {
    limit: u32,
    /// The wire id of its request on the current connection, or `None` while there is none.
    sent_as: Option<u64>,
}

/// What a request sent on the current connection was for.
#[derive(Clone, Copy, Debug)]
enum InFlight {
    Request(RequestId),
    Subscribe(SubscriptionId),
    Unsubscribe(SubscriptionId),
    PageLoad(SubscriptionId),
    /// A [`ClientSession::ping`].
    Ping,
    TerminalResize,
}

/// The client session, which outlives every connection.
#[derive(Debug)]
pub struct ClientSession {
    config: ClientConfig,
    /// Per-connection auth override set by [`connected_with_auth`](Self::connected_with_auth).
    connection_auth: Option<ClientAuth>,
    /// The Device that the session has [paired](ClientAuth::Pair) as.
    paired_as: Option<Ulid>,
    state: State,
    outputs: VecDeque<Output>,
    next_request_id: u64,
    requests: BTreeMap<RequestId, TrackedRequest>,
    subscriptions: BTreeMap<SubscriptionId, Subscription>,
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
            connection_auth: None,
            paired_as: None,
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
    /// `server_hello`, then authenticates with [`ClientConfig::auth`]. A call while a
    /// transport is already up first treats that one as dropped.
    pub fn connected(&mut self) {
        self.begin_connection(None);
    }

    /// Like [`connected`](Self::connected), using `auth` for this connection's handshake
    /// instead of [`ClientConfig::auth`], such as when one Environment fails over between
    /// WebSocket and SSH Routes.
    pub fn connected_with_auth(&mut self, auth: ClientAuth) {
        self.begin_connection(Some(auth));
    }

    fn begin_connection(&mut self, auth: Option<ClientAuth>) {
        if self.state == State::Stopped {
            return;
        }
        self.disconnected();
        self.connection_auth = auth;
        self.state = State::AwaitingServerHello;
    }

    /// The transport dropped, or its owner closed it. Every request in flight on it stays
    /// tracked and is re-sent on the next connection (except connection-scoped `view_activity` and
    /// `view_close` requests, which clients send fresh after reconnect), every Thread log and
    /// Environment index subscription resumes from its committed cursor, and every View of a
    /// Terminal is attached again.
    pub fn disconnected(&mut self) {
        match self.state {
            State::Stopped => return,
            State::Disconnected => {
                self.outputs
                    .retain(|output| matches!(output, Output::Event(_)));
                return;
            }
            State::Open => self.event(ClientEvent::Disconnected),
            State::AwaitingServerHello | State::AwaitingWelcome(_) => {}
        }
        self.connection_auth = None;
        self.state = State::Disconnected;
        self.next_wire_id = 1;
        self.in_flight.clear();
        // Frames not yet sent belonged to the old connection; what they asked for is
        // re-sent on the next one, except connection-scoped view reports that the app sends
        // fresh after each reconnect. Events still stand.
        self.outputs
            .retain(|output| matches!(output, Output::Event(_)));
        self.requests
            .retain(|_, request| !is_connection_scoped_view_request(&request.body));
        // Subscriptions don't outlive the connection on the server, so neither does an
        // unsubscribe's wait.
        for subscription_id in std::mem::take(&mut self.closing).into_keys() {
            self.event(ClientEvent::Unsubscribed { subscription_id });
        }
        for subscription in self.subscriptions.values_mut() {
            match subscription {
                Subscription::Resumable(ResumableSubscription { stream, .. }) => match stream {
                    StreamState::ThreadLog(log) => {
                        log.snapshot.clear();
                        if let Some(page) = &mut log.page {
                            page.sent_as = None;
                        }
                    }
                    StreamState::EnvironmentIndex { snapshot, .. } => snapshot.clear(),
                },
                Subscription::Terminal(terminal) => terminal.state = TerminalState::Detached,
            }
        }
    }

    /// The transport can't reach a server, and its owner won't try again, because of `reason`.
    /// Like a refusal by the server, that stops the session.
    pub fn unreachable(&mut self, reason: String) {
        if self.state == State::Stopped {
            return;
        }
        self.disconnected();
        self.state = State::Stopped;
        self.event(ClientEvent::Unreachable { reason });
    }

    /// Handles one frame from the server.
    pub fn handle_frame(&mut self, frame: Frame) {
        let frame = match frame {
            Frame::Control(frame) => frame,
            Frame::Stream { stream_id, bytes } => {
                if self.state == State::Open {
                    self.handle_terminal_bytes(stream_id, bytes);
                }
                return;
            }
        };
        match (self.state, frame) {
            (State::AwaitingServerHello, ControlFrame::ServerHello(server_hello)) => {
                if let Some(expected) = self.config.pinned_environment_id
                    && server_hello.environment_id != expected
                {
                    self.disconnected();
                    self.outputs.push_back(Output::EnvironmentMismatch {
                        expected,
                        actual: server_hello.environment_id,
                    });
                    self.outputs.push_back(Output::Close);
                    return;
                }
                let auth = self.connection_auth.take();
                let auth = auth.as_ref().unwrap_or(&self.config.auth);
                let hello = self.config.hello(&server_hello, auth, self.paired_as);
                self.send(ControlFrame::Hello(hello));
                self.state = State::AwaitingWelcome(server_hello.environment_id);
            }
            (State::AwaitingWelcome(environment_id), ControlFrame::Welcome { device_id }) => {
                if let Some(device_id) = device_id {
                    self.paired_as = Some(device_id);
                    self.event(ClientEvent::Paired { device_id });
                }
                self.open(environment_id);
            }
            (State::AwaitingWelcome(_), ControlFrame::Rejected { reason }) => {
                self.state = State::Stopped;
                self.event(ClientEvent::Rejected { reason });
                self.outputs.push_back(Output::Close);
            }
            (State::Open, ControlFrame::Response(response)) => self.handle_response(response),
            (State::Open, ControlFrame::ThreadLogSnapshotChunk(chunk)) => {
                self.handle_snapshot_chunk(chunk);
            }
            (State::Open, ControlFrame::ThreadLogSnapshotEnd(end)) => self.handle_snapshot_end(end),
            (State::Open, ControlFrame::ThreadLogEntry(entry)) => self.handle_entry(*entry),
            (State::Open, ControlFrame::EnvironmentIndexSnapshotChunk(chunk)) => {
                self.handle_index_snapshot_chunk(chunk);
            }
            (State::Open, ControlFrame::EnvironmentIndexSnapshotEnd(end)) => {
                self.handle_index_snapshot_end(end);
            }
            (State::Open, ControlFrame::EnvironmentIndexChange(change)) => {
                self.handle_index_change(change);
            }
            (State::Open, ControlFrame::TerminalResync(resync)) => {
                self.handle_terminal_resync(resync);
            }
            (State::Open, ControlFrame::NotificationClicked(click)) => {
                self.event(ClientEvent::NotificationClicked { click });
            }
            (
                State::AwaitingServerHello | State::AwaitingWelcome(_) | State::Open,
                ControlFrame::Close { reason },
            ) => {
                self.event(ClientEvent::Closed { reason });
            }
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
    /// A request whose encoded frame exceeds [`MAX_FRAME_LEN`] (counting the length-prefixed
    /// framing's kind byte) is answered here with [`ErrorCode::AttachmentTooLarge`] for
    /// `attachment_upload` or [`ErrorCode::RequestTooLarge`] for any other request, without
    /// tracking or sending it.
    /// Connection-scoped `view_activity` and `view_close` requests are dropped instead of queued
    /// while disconnected.
    /// Subscriptions go through [`subscribe_thread_log`](Self::subscribe_thread_log),
    /// [`subscribe_thread_log_tail`](Self::subscribe_thread_log_tail),
    /// [`subscribe_environment_index`](Self::subscribe_environment_index) and
    /// [`attach_terminal`](Self::attach_terminal), older items through
    /// [`load_older`](Self::load_older), and a View's size through
    /// [`resize_terminal`](Self::resize_terminal), not through here.
    pub fn request(&mut self, body: RequestBody, client_request_id: Option<UuidV7>) -> RequestId {
        let request_id = RequestId(self.next_request_id);
        self.next_request_id += 1;
        if self.reject_if_oversized(request_id, client_request_id, &body) {
            return request_id;
        }
        if is_connection_scoped_view_request(&body) && self.state != State::Open {
            return request_id;
        }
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
        self.subscribe_to_log(thread_id, cursor, None)
    }

    /// Like [`subscribe_thread_log`](Self::subscribe_thread_log) without a cursor, but for a
    /// [tail window](crate::stream#tail-windows): each snapshot holds only the last `tail`
    /// items, and [`load_older`](Self::load_older) gets the ones before them.
    pub fn subscribe_thread_log_tail(&mut self, thread_id: ThreadId, tail: u32) -> SubscriptionId {
        self.subscribe_to_log(thread_id, None, Some(tail))
    }

    /// Loads up to `limit` items from before the oldest that a Thread log subscription holds,
    /// now if the connection is open or else once it is. [`ClientEvent::ThreadLogPage`] reports
    /// them once the subscription holds them, and [`ClientEvent::ThreadLogPageFailed`] that the
    /// server refused.
    ///
    /// A [`ClientEvent::ThreadLogSnapshot`] that comes first ends the load, because the
    /// snapshot replaces the items it was to join, and neither of those events follows. A server
    /// that still has to send such a snapshot can also refuse the load just before it. This
    /// does nothing when the subscription holds no items yet or is already loading some.
    pub fn load_older(&mut self, subscription_id: SubscriptionId, limit: u32) {
        let open = self.state == State::Open;
        let Some(log) = self.thread_log_mut(subscription_id) else {
            return;
        };
        if log.items.is_empty() || log.page.is_some() {
            return;
        }
        log.page = Some(PageLoad {
            limit,
            sent_as: None,
        });
        if open {
            self.send_page_load(subscription_id);
        }
    }

    /// Subscribes to the Environment index under the lowest subscription id that is free, now
    /// if the connection is open or else once it is. It always starts with a snapshot, so its
    /// records are the whole index from then on.
    pub fn subscribe_environment_index(&mut self) -> SubscriptionId {
        self.subscribe(Subscription::Resumable(ResumableSubscription {
            committed: None,
            stream: StreamState::EnvironmentIndex {
                records: IndexRecords::new(),
                snapshot: Vec::new(),
            },
        }))
    }

    /// Attaches a View of `size` to a Terminal, under the lowest subscription id that is free,
    /// now if the connection is open or else once it is. The View stays attached across
    /// connections until it is [detached](Self::unsubscribe): each one attaches it again and
    /// reports [`ClientEvent::TerminalAttached`] with a fresh snapshot.
    pub fn attach_terminal(
        &mut self,
        terminal_id: TerminalId,
        size: TerminalSize,
    ) -> SubscriptionId {
        self.subscribe(Subscription::Terminal(TerminalSubscription {
            terminal_id,
            size,
            state: TerminalState::Detached,
        }))
    }

    /// Sends input to the Terminal attached as `subscription_id`. It is sent at most once:
    /// without an open connection it is dropped, and what a dropped connection lost isn't sent
    /// again, so keys pressed while Steady is away don't reach the program later. It does
    /// nothing when no Terminal is attached under this id.
    pub fn terminal_input(&mut self, subscription_id: SubscriptionId, bytes: &[u8]) {
        if self.state == State::Open && self.terminal_mut(subscription_id).is_some() {
            self.outputs
                .extend(Frame::stream(subscription_id, bytes, MAX_STREAM_BYTES).map(Output::Send));
        }
    }

    /// Changes the size of the View attached as `subscription_id`, now if the connection is
    /// open or else when it is next attached. When that changes the Terminal's own size, the
    /// server follows with a [`ClientEvent::TerminalResync`]. It does nothing when no Terminal
    /// is attached under this id.
    pub fn resize_terminal(&mut self, subscription_id: SubscriptionId, size: TerminalSize) {
        let Some(terminal) = self.terminal_mut(subscription_id) else {
            return;
        };
        terminal.size = size;
        if self.state == State::Open {
            let body = RequestBody::TerminalResize {
                subscription_id,
                size,
            };
            self.send_wire(InFlight::TerminalResize, None, body);
        }
    }

    /// Pings the server for [keepalive](crate::keepalive), if the connection is open. The app
    /// hears nothing of it, and it isn't re-sent. The session's owner, which has the clock,
    /// decides when.
    pub fn ping(&mut self) {
        if self.state == State::Open {
            self.send_wire(InFlight::Ping, None, RequestBody::Ping);
        }
    }

    /// Ends a subscription. For a Terminal's, that detaches the View, and the Terminal keeps
    /// running. The session forgets the subscription at once and delivers nothing more for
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
        let subscription = self.resumable(subscription_id)?;
        match &subscription.stream {
            StreamState::ThreadLog(log) => Some((subscription.committed, &log.items)),
            StreamState::EnvironmentIndex { .. } => None,
        }
    }

    /// The records an Environment index subscription holds, and the cursor committed with
    /// them, or `None` when no such subscription is open. The cursor is `None`, and there are
    /// no records, until the first snapshot.
    pub fn environment_index(
        &self,
        subscription_id: SubscriptionId,
    ) -> Option<(Option<Cursor>, &IndexRecords)> {
        let subscription = self.resumable(subscription_id)?;
        match &subscription.stream {
            StreamState::EnvironmentIndex { records, .. } => {
                Some((subscription.committed, records))
            }
            StreamState::ThreadLog(_) => None,
        }
    }

    /// Whether the handshake has succeeded and the connection hasn't dropped since.
    pub fn is_open(&self) -> bool {
        self.state == State::Open
    }

    /// Whether the server refused the client or can't be reached, so its owner should stop
    /// reconnecting.
    pub fn is_stopped(&self) -> bool {
        self.state == State::Stopped
    }

    /// The next thing the owner must do, or `None` until the session is fed more input.
    pub fn poll_output(&mut self) -> Option<Output> {
        self.outputs.pop_front()
    }

    fn subscribe_to_log(
        &mut self,
        thread_id: ThreadId,
        cursor: Option<Cursor>,
        tail: Option<u32>,
    ) -> SubscriptionId {
        self.subscribe(Subscription::Resumable(ResumableSubscription {
            committed: cursor,
            stream: StreamState::ThreadLog(ThreadLogState {
                thread_id,
                tail,
                items: Items::new(),
                snapshot: Vec::new(),
                page: None,
            }),
        }))
    }

    fn subscribe(&mut self, subscription: Subscription) -> SubscriptionId {
        let subscription_id = (1..)
            .find(|id| !self.subscriptions.contains_key(id) && !self.closing.contains_key(id))
            .expect("fewer than 2^32 subscriptions are open");
        self.subscriptions.insert(subscription_id, subscription);
        if self.state == State::Open {
            self.send_subscribe(subscription_id);
        }
        subscription_id
    }

    /// The handshake succeeded: subscriptions resume, then unanswered requests are re-sent.
    fn open(&mut self, environment_id: Ulid) {
        self.state = State::Open;
        self.event(ClientEvent::Connected { environment_id });
        let subscriptions: Vec<SubscriptionId> = self.subscriptions.keys().copied().collect();
        for subscription_id in subscriptions {
            self.send_subscribe(subscription_id);
            self.send_page_load(subscription_id);
        }
        let mut kept = BTreeMap::new();
        for (request_id, request) in std::mem::take(&mut self.requests) {
            if self.reject_if_oversized(request_id, request.client_request_id, &request.body) {
                continue;
            }
            self.send_request(request_id, &request);
            kept.insert(request_id, request);
        }
        self.requests = kept;
    }

    fn resumable(&self, subscription_id: SubscriptionId) -> Option<&ResumableSubscription> {
        match self.subscriptions.get(&subscription_id)? {
            Subscription::Resumable(subscription) => Some(subscription),
            Subscription::Terminal(_) => None,
        }
    }

    fn resumable_mut(
        &mut self,
        subscription_id: SubscriptionId,
    ) -> Option<&mut ResumableSubscription> {
        match self.subscriptions.get_mut(&subscription_id)? {
            Subscription::Resumable(subscription) => Some(subscription),
            Subscription::Terminal(_) => None,
        }
    }

    fn thread_log_mut(&mut self, subscription_id: SubscriptionId) -> Option<&mut ThreadLogState> {
        match &mut self.resumable_mut(subscription_id)?.stream {
            StreamState::ThreadLog(log) => Some(log),
            StreamState::EnvironmentIndex { .. } => None,
        }
    }

    fn terminal_mut(
        &mut self,
        subscription_id: SubscriptionId,
    ) -> Option<&mut TerminalSubscription> {
        match self.subscriptions.get_mut(&subscription_id)? {
            Subscription::Terminal(terminal) => Some(terminal),
            Subscription::Resumable(_) => None,
        }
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
                    if self.resumable(subscription_id).is_some() {
                        self.event(ClientEvent::Subscribed { subscription_id });
                    }
                }
                Outcome::Result(ResponseBody::TerminalAttached { size, snapshot_len }) => {
                    self.start_terminal_snapshot(
                        subscription_id,
                        SnapshotCause::Attach,
                        size,
                        snapshot_len,
                    );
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
            InFlight::PageLoad(subscription_id) => {
                self.handle_page(subscription_id, response);
            }
            // A resync says when the Terminal's size changes. The server refuses a resize only
            // when the attach before it failed, which the app has already heard.
            InFlight::TerminalResize => {}
            // That it arrived is all it is for.
            InFlight::Ping => {}
        }
    }

    fn handle_snapshot_chunk(&mut self, chunk: ThreadLogSnapshotChunk) {
        if let Some(log) = self.thread_log_mut(chunk.subscription_id) {
            log.snapshot.extend(chunk.items);
        }
    }

    fn handle_snapshot_end(&mut self, end: ThreadLogSnapshotEnd) {
        let Some(ResumableSubscription {
            committed,
            stream: StreamState::ThreadLog(log),
        }) = self.resumable_mut(end.subscription_id)
        else {
            return;
        };
        log.items = std::mem::take(&mut log.snapshot).into_iter().collect();
        *committed = Some(end.cursor);
        // A page still on its way was to join the items that are gone.
        log.page = None;
        let items = log.items.clone();
        self.event(ClientEvent::ThreadLogSnapshot {
            subscription_id: end.subscription_id,
            cursor: end.cursor,
            items,
        });
    }

    /// Puts a page of older items before the ones the subscription holds. The server folded it
    /// as far as what it had sent by then, which is what the subscription has committed now.
    fn handle_page(&mut self, subscription_id: SubscriptionId, response: Response) {
        let Some(log) = self.thread_log_mut(subscription_id) else {
            return;
        };
        if log.page.as_ref().and_then(|page| page.sent_as) != Some(response.id) {
            return;
        }
        log.page = None;
        let event = match response.outcome {
            Outcome::Result(ResponseBody::ThreadLogPage { items, has_older }) => {
                let held = std::mem::take(&mut log.items);
                log.items = items.iter().cloned().chain(held).collect();
                ClientEvent::ThreadLogPage {
                    subscription_id,
                    items: items.into_iter().collect(),
                    has_older,
                }
            }
            Outcome::Result(_) => return,
            Outcome::Error(error) => ClientEvent::ThreadLogPageFailed {
                subscription_id,
                error,
            },
        };
        self.event(event);
    }

    fn handle_entry(&mut self, entry: ThreadLogEntry) {
        let Some(subscription) = self.resumable_mut(entry.subscription_id) else {
            return;
        };
        // An entry the subscription already holds changes nothing.
        if subscription.holds(&entry.cursor) {
            return;
        }
        let StreamState::ThreadLog(log) = &mut subscription.stream else {
            return;
        };
        log.items = fold(std::mem::take(&mut log.items), &entry.entry);
        subscription.committed = Some(entry.cursor);
        self.event(ClientEvent::ThreadLogEntry {
            subscription_id: entry.subscription_id,
            cursor: entry.cursor,
            entry: Box::new(entry.entry),
        });
    }

    fn handle_index_snapshot_chunk(&mut self, chunk: EnvironmentIndexSnapshotChunk) {
        if let Some(ResumableSubscription {
            stream: StreamState::EnvironmentIndex { snapshot, .. },
            ..
        }) = self.resumable_mut(chunk.subscription_id)
        {
            snapshot.extend(chunk.records);
        }
    }

    fn handle_index_snapshot_end(&mut self, end: EnvironmentIndexSnapshotEnd) {
        let Some(ResumableSubscription {
            committed,
            stream: StreamState::EnvironmentIndex { records, snapshot },
        }) = self.resumable_mut(end.subscription_id)
        else {
            return;
        };
        *records = std::mem::take(snapshot).into_iter().collect();
        *committed = Some(end.cursor);
        let records = records.clone();
        self.event(ClientEvent::EnvironmentIndexSnapshot {
            subscription_id: end.subscription_id,
            cursor: end.cursor,
            records,
        });
    }

    fn handle_index_change(&mut self, change: EnvironmentIndexChange) {
        let EnvironmentIndexChange {
            subscription_id,
            cursor,
            change,
        } = change;
        let Some(subscription) = self.resumable_mut(subscription_id) else {
            return;
        };
        // A change the subscription already holds changes nothing.
        if subscription.holds(&cursor) {
            return;
        }
        let StreamState::EnvironmentIndex { records, .. } = &mut subscription.stream else {
            return;
        };
        records.apply(change.clone());
        subscription.committed = Some(cursor);
        self.event(ClientEvent::EnvironmentIndexChange {
            subscription_id,
            cursor,
            change,
        });
    }

    fn handle_terminal_resync(&mut self, resync: TerminalResync) {
        let Some(terminal) = self.terminal_mut(resync.subscription_id) else {
            return;
        };
        let cause = match &terminal.state {
            TerminalState::Detached => return,
            // It replaces a snapshot the app hasn't seen, so what that one was for still stands.
            TerminalState::Snapshot(replaced) => replaced.cause,
            TerminalState::Live => SnapshotCause::Resync,
        };
        self.start_terminal_snapshot(
            resync.subscription_id,
            cause,
            resync.size,
            resync.snapshot_len,
        );
    }

    /// The server says that a snapshot of `len` bytes follows for a Terminal, in place of
    /// anything still arriving for it.
    fn start_terminal_snapshot(
        &mut self,
        subscription_id: SubscriptionId,
        cause: SnapshotCause,
        size: TerminalSize,
        len: u64,
    ) {
        if let Some(terminal) = self.terminal_mut(subscription_id) {
            terminal.state = TerminalState::Snapshot(ArrivingSnapshot {
                cause,
                size,
                len,
                bytes: Vec::new(),
            });
            self.finish_terminal_snapshot(subscription_id);
        }
    }

    /// Reports a Terminal's snapshot if all of it has arrived.
    fn finish_terminal_snapshot(&mut self, subscription_id: SubscriptionId) {
        let Some(terminal) = self.terminal_mut(subscription_id) else {
            return;
        };
        let TerminalState::Snapshot(snapshot) = &mut terminal.state else {
            return;
        };
        if (snapshot.bytes.len() as u64) < snapshot.len {
            return;
        }
        let (cause, size) = (snapshot.cause, snapshot.size);
        let snapshot = std::mem::take(&mut snapshot.bytes);
        terminal.state = TerminalState::Live;
        self.event(match cause {
            SnapshotCause::Attach => ClientEvent::TerminalAttached {
                subscription_id,
                size,
                snapshot,
            },
            SnapshotCause::Resync => ClientEvent::TerminalResync {
                subscription_id,
                size,
                snapshot,
            },
        });
    }

    /// Handles a binary frame: some of a Terminal's snapshot, or its live output. The server
    /// never puts both in one frame.
    fn handle_terminal_bytes(&mut self, subscription_id: SubscriptionId, bytes: Vec<u8>) {
        let Some(terminal) = self.terminal_mut(subscription_id) else {
            return;
        };
        match &mut terminal.state {
            TerminalState::Detached => {}
            TerminalState::Snapshot(snapshot) => {
                snapshot.bytes.extend_from_slice(&bytes);
                self.finish_terminal_snapshot(subscription_id);
            }
            TerminalState::Live => self.event(ClientEvent::TerminalOutput {
                subscription_id,
                bytes,
            }),
        }
    }

    fn send_subscribe(&mut self, subscription_id: SubscriptionId) {
        let stream = match &self.subscriptions[&subscription_id] {
            Subscription::Resumable(ResumableSubscription { committed, stream }) => match stream {
                StreamState::ThreadLog(log) => Stream::ThreadLog {
                    thread_id: log.thread_id.clone(),
                    cursor: *committed,
                    tail: log.tail,
                },
                StreamState::EnvironmentIndex { .. } => {
                    Stream::EnvironmentIndex { cursor: *committed }
                }
            },
            Subscription::Terminal(terminal) => Stream::Terminal {
                terminal_id: terminal.terminal_id.clone(),
                size: terminal.size,
            },
        };
        let body = RequestBody::Subscribe {
            subscription_id,
            stream,
        };
        self.send_wire(InFlight::Subscribe(subscription_id), None, body);
    }

    /// Asks for the page a subscription is loading, if it is loading one.
    fn send_page_load(&mut self, subscription_id: SubscriptionId) {
        let Some(log) = self.thread_log_mut(subscription_id) else {
            return;
        };
        let (Some(page), Some(oldest)) = (&log.page, log.items.as_slice().first()) else {
            return;
        };
        let body = RequestBody::ThreadLogPage {
            subscription_id,
            before: oldest.id.clone(),
            limit: page.limit,
        };
        let id = self.send_wire(InFlight::PageLoad(subscription_id), None, body);
        if let Some(log) = self.thread_log_mut(subscription_id)
            && let Some(page) = &mut log.page
        {
            page.sent_as = Some(id);
        }
    }

    fn send_request(&mut self, request_id: RequestId, request: &TrackedRequest) {
        self.send_wire(
            InFlight::Request(request_id),
            request.client_request_id,
            request.body.clone(),
        );
    }

    fn reject_if_oversized(
        &mut self,
        request_id: RequestId,
        client_request_id: Option<UuidV7>,
        body: &RequestBody,
    ) -> bool {
        let Some(error) = oversized_request_error(self.next_wire_id, client_request_id, body)
        else {
            return false;
        };
        self.event(ClientEvent::Response {
            request_id,
            outcome: Outcome::Error(error),
        });
        true
    }

    /// Sends a request on the current connection, and returns its wire id.
    fn send_wire(
        &mut self,
        in_flight: InFlight,
        client_request_id: Option<UuidV7>,
        body: RequestBody,
    ) -> u64 {
        let id = self.next_wire_id;
        self.next_wire_id += 1;
        self.in_flight.insert(id, in_flight);
        self.send(ControlFrame::Request(Request {
            id,
            client_request_id,
            body,
        }));
        id
    }

    fn send(&mut self, frame: ControlFrame) {
        self.outputs.push_back(Output::Send(Frame::Control(frame)));
    }

    fn event(&mut self, event: ClientEvent) {
        self.outputs.push_back(Output::Event(event));
    }
}

/// Whether `body` holds for the current connection only and is sent anew by the client after
/// reconnect rather than queued or replayed.
fn is_connection_scoped_view_request(body: &RequestBody) -> bool {
    matches!(
        body,
        RequestBody::ViewActivity { .. } | RequestBody::ViewClose { .. }
    )
}

/// Borrowed mirror of `ControlFrame::Request(Request)` so size checks avoid cloning `body`.
/// `client_session::request_frame_limit_counts_envelope_and_kind_byte_exactly` verifies exact
/// byte parity with `length_prefixed::encode`.
#[derive(Serialize)]
struct RequestFrameRef<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_request_id: Option<UuidV7>,
    body: &'a RequestBody,
}

/// More than the frame envelope (kind byte, `type`, `id`, optional `client_request_id`,
/// `body` tag, and field names) takes up for the bounded request variants below.
const REQUEST_ENVELOPE_BOUND: usize = 1024;

/// If sending `body` with `wire_id` and `client_request_id` exceeds [`MAX_FRAME_LEN`] in the
/// stricter (length-prefixed) framing, returns the local error response for it.
fn oversized_request_error(
    wire_id: u64,
    client_request_id: Option<UuidV7>,
    body: &RequestBody,
) -> Option<RequestError> {
    if !request_exceeds_max_frame(wire_id, client_request_id, body) {
        return None;
    }
    Some(if matches!(body, RequestBody::AttachmentUpload { .. }) {
        RequestError::new(
            ErrorCode::AttachmentTooLarge,
            format!("a file can't have more than {MAX_ATTACHMENT_LEN} bytes"),
        )
    } else {
        RequestError::new(
            ErrorCode::RequestTooLarge,
            format!("a request frame can't have more than {MAX_FRAME_LEN} bytes"),
        )
    })
}

fn request_exceeds_max_frame(
    wire_id: u64,
    client_request_id: Option<UuidV7>,
    body: &RequestBody,
) -> bool {
    if let Some((lower, upper)) = request_size_bounds(body) {
        if upper.saturating_add(REQUEST_ENVELOPE_BOUND) <= MAX_FRAME_LEN {
            return false;
        }
        if lower >= MAX_FRAME_LEN {
            return true;
        }
    }
    // Length-prefixed framing counts one kind byte before the JSON payload.
    json_exceeds(
        &RequestFrameRef {
            kind: "request",
            id: wire_id,
            client_request_id,
            body,
        },
        MAX_FRAME_LEN - 1,
    )
}

/// Cheap `(lower, upper)` bounds on the variable-length JSON bytes of large request bodies.
/// Returning `None` falls through to exact JSON length counting.
fn request_size_bounds(body: &RequestBody) -> Option<(usize, usize)> {
    match body {
        RequestBody::AttachmentUpload { name, bytes } => {
            let len = base64_len(bytes);
            Some((len, escaped_upper_bound(name).saturating_add(len)))
        }
        RequestBody::ThreadSend {
            thread_id,
            text,
            follow_up: _,
            attachments,
        }
        | RequestBody::ThreadInterruptAndSend {
            thread_id,
            text,
            attachments,
        } => {
            let att = attachments_upper_bound(attachments);
            let upper = escaped_upper_bound(thread_id.as_str())
                .saturating_add(escaped_upper_bound(text))
                .saturating_add(att);
            Some((text.len(), upper))
        }
        RequestBody::ThreadQueueEdit {
            thread_id,
            item_id,
            text,
            attachments,
        } => {
            let att = attachments.as_deref().map_or(0, attachments_upper_bound);
            let upper = escaped_upper_bound(thread_id.as_str())
                .saturating_add(escaped_upper_bound(item_id.as_str()))
                .saturating_add(escaped_upper_bound(text))
                .saturating_add(att);
            Some((text.len(), upper))
        }
        RequestBody::ThreadSetDraft {
            thread_id,
            text,
            attachments,
        } => {
            let text_len = text.as_deref().map_or(0, str::len);
            let att = attachments.as_deref().map_or(0, attachments_upper_bound);
            let upper = escaped_upper_bound(thread_id.as_str())
                .saturating_add(opt_escaped_upper_bound(text.as_deref()))
                .saturating_add(att);
            Some((text_len, upper))
        }
        RequestBody::SubagentSteer {
            thread_id,
            subagent_id,
            text,
        } => {
            let upper = escaped_upper_bound(thread_id.as_str())
                .saturating_add(escaped_upper_bound(subagent_id.as_str()))
                .saturating_add(escaped_upper_bound(text));
            Some((text.len(), upper))
        }
        RequestBody::SettingsReplace { base, text } => {
            let upper =
                escaped_upper_bound(base.as_str()).saturating_add(escaped_upper_bound(text));
            Some((text.len(), upper))
        }
        RequestBody::TerminalOpen(open) => {
            let TerminalOpen {
                project_id,
                thread_id,
                cwd,
                command,
                on_exit: _,
                input_file,
                ephemeral: _,
                placement,
            } = open.as_ref();
            let placement_upper = match placement {
                None | Some(TerminalOpenPlacement::ConversationPane) => 0,
                Some(TerminalOpenPlacement::NewTab { position }) => match position {
                    NewTabPosition::AfterConversation | NewTabPosition::End => 0,
                    NewTabPosition::After { tab_id } => escaped_upper_bound(tab_id.as_str()),
                },
                Some(TerminalOpenPlacement::Split {
                    terminal_id,
                    direction: _,
                }) => escaped_upper_bound(terminal_id.as_str()),
            };
            let (input_lower, input_upper) =
                input_file
                    .as_ref()
                    .map_or((0, 0), |TerminalInputFile { name, bytes }| {
                        let bytes_len = base64_len(bytes);
                        (
                            bytes_len,
                            escaped_upper_bound(name).saturating_add(bytes_len),
                        )
                    });
            let lower = cwd
                .as_deref()
                .map_or(0, str::len)
                .saturating_add(command.as_deref().map_or(0, str::len))
                .saturating_add(input_lower);
            let upper = opt_escaped_upper_bound(project_id.as_ref().map(|id| id.as_str()))
                .saturating_add(opt_escaped_upper_bound(
                    thread_id.as_ref().map(|id| id.as_str()),
                ))
                .saturating_add(opt_escaped_upper_bound(cwd.as_deref()))
                .saturating_add(opt_escaped_upper_bound(command.as_deref()))
                .saturating_add(input_upper)
                .saturating_add(placement_upper);
            Some((lower, upper))
        }
        _ => None,
    }
}

/// JSON writes every UTF-8 byte in at most 6 bytes (control chars as `\u00XX`).
fn escaped_upper_bound(text: &str) -> usize {
    text.len().saturating_mul(6)
}

fn opt_escaped_upper_bound(text: Option<&str>) -> usize {
    text.map_or(0, escaped_upper_bound)
}

fn attachments_upper_bound(attachments: &[ContentRef]) -> usize {
    attachments.iter().fold(0usize, |acc, content_ref| {
        acc.saturating_add(escaped_upper_bound(content_ref.as_str()).saturating_add(3))
    })
}

fn base64_len(bytes: &[u8]) -> usize {
    bytes.len().div_ceil(3).saturating_mul(4)
}
