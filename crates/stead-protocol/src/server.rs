//! The server session: a sans-IO state machine for one connection, which Steady core wires
//! to its listeners and its storage.
//!
//! Steady core feeds the session every frame the client sends, through
//! [`handle_frame`](ServerSession::handle_frame), with the current time, and after each
//! call drains [`poll_output`](ServerSession::poll_output), sending each frame in order and
//! closing the connection when told to. The session never touches a socket, a clock or a
//! database: it reaches Steady core only through the traits and hooks it is given, which
//! one value, the session's `steady`, implements.
//!
//! The session runs the [handshake](crate::handshake): it speaks first, with a
//! `server_hello`, then answers the client's `hello` with `welcome` or `rejected`. Once the
//! connection is open, it answers each [request](crate::request):
//!
//! - It answers `ping` itself.
//! - It refuses a mutating request without a `client_request_id`.
//! - It answers a mutating request whose [`DedupeKey`] the [`DedupeStore`] has a response
//!   for, recorded within [`DEDUPE_WINDOW`], with that response, and doesn't apply it.
//! - It answers `subscribe` and `unsubscribe` itself, and delivers each subscription's
//!   [stream](crate::stream), reading through the stream kind's cursor source, the
//!   [`ThreadLogSource`] or the [`EnvironmentIndexSource`], or, for a Terminal, through the
//!   [`TerminalSource`].
//! - It answers `thread_log_page` itself, reading through the [`ThreadLogSource`].
//! - It answers `terminal_resize` itself, and passes it and the client's input on to the
//!   [`TerminalSource`].
//! - It hands every other request to the [`RequestHandler`].
//!
//! When a Thread's log changes, Steady core calls
//! [`thread_log_changed`](ServerSession::thread_log_changed) on every session, and each
//! session sends its subscribers the entries after the last cursor it sent them. So a
//! subscriber gets every entry exactly once, however its resume and the live entries
//! interleave. The Environment index works the same way, through
//! [`environment_index_changed`](ServerSession::environment_index_changed).
//!
//! An item or entry of a Thread's log that is too large for a frame is sent [cut
//! short](crate::thread_log::limit), so it can't end the connection.
//!
//! A Terminal's bytes come from Steady core instead. While a View is attached, Steady core
//! passes the session the Terminal's live output with
//! [`terminal_output`](ServerSession::terminal_output), and calls
//! [`terminal_resync`](ServerSession::terminal_resync) when the Terminal's size changes.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use crate::codec::{Frame, MAX_STREAM_BYTES};
use crate::environment_index::{INDEX_RETENTION, IndexChange, IndexRecord, IndexRecords};
use crate::handshake::{
    Auth, Build, Capabilities, Hello, PROTOCOL_MAJOR, RejectReason, ServerHello, Upgrade,
};
use crate::request::{
    DEDUPE_WINDOW, ErrorCode, Outcome, Request, RequestBody, RequestError, Response, ResponseBody,
};
use crate::stream::{
    Cursor, EnvironmentIndexChange, EnvironmentIndexSnapshotChunk, EnvironmentIndexSnapshotEnd,
    Stream, SubscriptionId, TerminalResync, ThreadLogEntry, ThreadLogSnapshotChunk,
    ThreadLogSnapshotEnd,
};
use crate::terminal::{TerminalId, TerminalSize};
use crate::thread_log::limit::{MAX_SENT_LEN, cut_entry, cut_item};
use crate::thread_log::{Entry, Item, ItemId, Items, ThreadId};
use crate::{ControlFrame, Nonce, Timestamp, Ulid, UuidV7};

/// The default for [`ServerConfig::snapshot_chunk_bytes`]: 1 MiB.
pub const DEFAULT_SNAPSHOT_CHUNK_BYTES: usize = 1024 * 1024;

/// How many events the session reads from a cursor source at a time.
const EVENTS_PER_READ: usize = 256;

/// What the server session needs to know about Steady and about the connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerConfig {
    /// The Environment this Steady belongs to.
    pub environment_id: Ulid,
    /// This Steady's build.
    pub build: Build,
    /// This Steady's capability flags.
    pub capabilities: Capabilities,
    /// The listener the client connected through.
    pub listener: Listener,
    /// How many bytes of items or records, as JSON, a snapshot chunk or a page holds at most,
    /// unless one is larger on its own, and how many bytes of a Terminal's snapshot a binary
    /// frame holds at most. [`DEFAULT_SNAPSHOT_CHUNK_BYTES`] suits Steady; fixtures use less
    /// to show chunking.
    pub snapshot_chunk_bytes: usize,
}

/// The listener a connection came through, which decides how the client may authenticate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Listener {
    /// The Unix socket, or the SSH bridge. The listener has already checked that the peer
    /// runs as Steady's own user, so the client may use `local` auth.
    Local,
    /// `/ws`, which anyone who can reach a Route may connect to.
    WebSocket,
}

/// Steady core's build-mismatch policy hook.
///
/// While the protocol major is 0, a client of another build is refused. On a local
/// connection, the session first asks this hook, so that a newer `stead` can make Steady
/// re-exec into its build instead.
pub trait BuildMismatchPolicy {
    /// Decides what to do about a local client whose build isn't this Steady's.
    fn local_build_mismatch(&mut self, client_build: &Build) -> BuildMismatchDecision;
}

/// What the [`BuildMismatchPolicy`] decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BuildMismatchDecision {
    /// Refuse the client with `build_mismatch`.
    Refuse,
    /// Steady core is re-executing into the client's build. The session closes the
    /// connection without a `rejected` frame, so the client reconnects, as it would after
    /// any restart, and meets the new build.
    ReExec,
}

/// Who a connection acts for, which Steady core authorizes requests by and dedupes them
/// under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Principal {
    /// A local connection, through the Unix socket or the SSH bridge.
    Local,
    /// A paired Device, by its id.
    Device(Ulid),
}

/// What a mutating request is deduped by: who sent it and the client's id for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DedupeKey {
    /// Who sent the request.
    pub principal: Principal,
    /// The request's `client_request_id`.
    pub client_request_id: UuidV7,
}

/// A response that Steady core recorded for a [`DedupeKey`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedResponse {
    /// When the request was applied and its response recorded.
    pub recorded_at: Timestamp,
    /// The response, without the connection-scoped id it was first sent under.
    pub outcome: Outcome,
}

/// Steady core's dedupe store: the responses to mutating requests, by [`DedupeKey`].
///
/// Steady core writes to it from its [`RequestHandler`], in the same transaction as the
/// change each response records. The session only reads it, and ignores a response
/// recorded [`DEDUPE_WINDOW`] or longer ago, so Steady core may prune old entries whenever
/// it likes.
pub trait DedupeStore {
    /// The response recorded for `key`, if there is one.
    fn recorded_response(&mut self, key: &DedupeKey) -> Option<RecordedResponse>;
}

/// Steady core's request handler, which applies every request the session doesn't answer
/// itself.
pub trait RequestHandler {
    /// Applies `body` for `principal` at `now`, and returns its outcome.
    ///
    /// For a mutating request, `dedupe_key` is set. The session has checked that the
    /// [`DedupeStore`] has no response for it within [`DEDUPE_WINDOW`], and the handler
    /// must record the outcome under it, with `now` as the time, in the same transaction
    /// as the change the request makes, so that a request is never applied without its
    /// response being recorded, or the other way round.
    ///
    /// Another connection of the same principal may have recorded a response for the key
    /// since the session checked: a re-send can race its original when Steady hasn't yet
    /// noticed the old connection drop. So inside that transaction the handler must look
    /// the key up again and, if it finds a response within [`DEDUPE_WINDOW`], return it
    /// without applying the request.
    fn handle_request(
        &mut self,
        principal: Principal,
        body: RequestBody,
        dedupe_key: Option<DedupeKey>,
        now: Timestamp,
    ) -> Outcome;
}

/// Where a Thread's log stands, from its [`ThreadLogSource`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadLogHead {
    /// The log's epoch and the seq of its last entry, or 0 when it has none.
    pub cursor: Cursor,
    /// The oldest seq the log still holds. Thread logs are never pruned, so this is 1; a
    /// cursor older than this can't resume.
    pub retained_from_seq: u64,
}

/// A Thread's log folded into items, from its [`ThreadLogSource`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadLogSnapshot {
    /// The cursor of the last entry folded in.
    pub cursor: Cursor,
    /// The [fold](crate::thread_log::fold) of every entry up to the cursor.
    pub items: Items,
}

/// Steady core's cursor source for Thread logs, which the session reads every Thread log
/// subscription through.
pub trait ThreadLogSource {
    /// Where the log of `thread_id` stands, or `None` when Steady has no such Thread.
    fn thread_log_head(&mut self, thread_id: &ThreadId) -> Option<ThreadLogHead>;

    /// Up to `limit` entries of the log of `thread_id` after `cursor`, in seq order and
    /// with no gaps, or as many as there are. `None` when the log's epoch is no longer the
    /// cursor's, or Steady no longer has the Thread.
    fn thread_log_entries_after(
        &mut self,
        thread_id: &ThreadId,
        cursor: &Cursor,
        limit: usize,
    ) -> Option<Vec<Entry>>;

    /// A snapshot of the whole log of `thread_id`, or `None` when Steady has no such Thread. It
    /// may be behind the head, for example if Steady caches snapshots: the session catches
    /// up from its cursor. The session takes the tail of it that a subscription asks for.
    fn thread_log_snapshot(&mut self, thread_id: &ThreadId) -> Option<ThreadLogSnapshot>;

    /// The [fold](crate::thread_log::fold) of every entry of the log of `thread_id` up to
    /// exactly `cursor`, which the session has sent. `None` when the log's epoch is no longer
    /// the cursor's. A Thread that Steady no longer has may give `None` or no items.
    fn thread_log_items_at(&mut self, thread_id: &ThreadId, cursor: &Cursor) -> Option<Items>;
}

/// Where the Environment index stands, from its [`EnvironmentIndexSource`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvironmentIndexHead {
    /// The index's epoch and the seq of its last change, or 0 when there has been none.
    pub cursor: Cursor,
    /// The seq of the oldest change Steady still has, or one past the head when it has none.
    /// A client that missed an older change can't resume.
    pub retained_from_seq: u64,
}

/// One change to the Environment index, as its [`EnvironmentIndexSource`] recorded it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedIndexChange {
    /// The change's position among all changes to the index, whatever their record kind. Seqs
    /// start at 1 and have no gaps.
    pub seq: u64,
    /// When Steady made the change.
    pub recorded_at: Timestamp,
    /// The change.
    pub change: IndexChange,
}

/// The whole Environment index at one point, from its [`EnvironmentIndexSource`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvironmentIndexSnapshot {
    /// The cursor of the last change the records include.
    pub cursor: Cursor,
    /// Every record.
    pub records: IndexRecords,
}

/// Steady core's cursor source for the Environment index, which the session reads every
/// index subscription through.
///
/// The session itself refuses to resume a client that missed a change recorded
/// [`INDEX_RETENTION`] or longer ago, and sends it a snapshot. So Steady core may prune the
/// changes that old, oldest first, whenever it likes, and must keep the newer ones.
///
/// No record may take more than [`MAX_RECORD_LEN`](crate::environment_index::MAX_RECORD_LEN)
/// bytes as JSON. The session sends records whole, and one too large for a frame would end every
/// connection that subscribes to the index.
pub trait EnvironmentIndexSource {
    /// Where the index stands, or `None` when Steady keeps no index, in which case the session
    /// refuses to stream it.
    fn environment_index_head(&mut self) -> Option<EnvironmentIndexHead>;

    /// Up to `limit` changes after `cursor`, in seq order and with no gaps, or as many as
    /// there are. `None` when the index's epoch is no longer the cursor's, or a change after
    /// the cursor has been pruned.
    fn environment_index_changes_after(
        &mut self,
        cursor: &Cursor,
        limit: usize,
    ) -> Option<Vec<RecordedIndexChange>>;

    /// A snapshot of the index, or `None` when Steady keeps none. It must include every change
    /// that has been pruned, because the session catches up from its cursor.
    fn environment_index_snapshot(&mut self) -> Option<EnvironmentIndexSnapshot>;
}

/// One View of a Terminal, attached through one session. Two attaches never share an id, even
/// under the same subscription id, so output meant for a View that has since detached can't
/// reach the one that took its place.
///
/// It is unique within its session only: Steady core pairs it with the connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TerminalViewId {
    subscription_id: SubscriptionId,
    /// How many attaches the session was asked for before this one.
    attach: u64,
}

/// What a Terminal shows at one point in its output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalSnapshot {
    /// The Terminal's size, which `bytes` were taken at.
    pub size: TerminalSize,
    /// The snapshot, as `stead-vt` encodes it.
    pub bytes: Vec<u8>,
}

/// Steady core's Terminals, which the session attaches Views to.
///
/// Steady core decides each Terminal's size: that of the View with the latest attach, resize
/// or input. When that changes the Terminal's size, it resizes the Terminal, takes a snapshot
/// in the same step, and gives it to every attached View with
/// [`ServerSession::terminal_resync`].
///
/// A session's Views last until they are detached or the session is dropped, and the session
/// doesn't detach what is left when the connection ends. Steady core sees that end itself, for
/// example in the `Drop` of its value here.
pub trait TerminalSource {
    /// Attaches `view`, which has this `size`, to the Terminal, and returns a fresh snapshot,
    /// taken after any resize the attach causes. The error is what the client is told, such as
    /// [`ErrorCode::UnknownTerminal`].
    ///
    /// From exactly where the snapshot was taken, Steady core passes the Terminal's output to
    /// [`ServerSession::terminal_output`], once this call has returned.
    fn attach_terminal(
        &mut self,
        view: TerminalViewId,
        terminal_id: &TerminalId,
        size: TerminalSize,
    ) -> Result<TerminalSnapshot, RequestError>;

    /// The attached `view` now has this `size`.
    fn resize_terminal_view(
        &mut self,
        view: TerminalViewId,
        terminal_id: &TerminalId,
        size: TerminalSize,
    );

    /// Gives the Terminal input from the attached `view`.
    fn terminal_input(&mut self, view: TerminalViewId, terminal_id: &TerminalId, bytes: Vec<u8>);

    /// Detaches `view`. It never stops the Terminal.
    fn detach_terminal(&mut self, view: TerminalViewId, terminal_id: &TerminalId);
}

/// Something Steady core must do for the session, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    /// Send this frame to the client.
    Send(Frame),
    /// Close the connection, after sending every frame before this one. The session
    /// produces nothing more.
    Close,
}

/// Where the connection is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    AwaitingHello,
    Open(Principal),
    Closed,
}

/// An open subscription.
#[derive(Debug)]
enum Subscription {
    Resumable(ResumableSubscription),
    Terminal(TerminalSubscription),
}

/// A View attached to a Terminal.
#[derive(Debug)]
struct TerminalSubscription {
    view: TerminalViewId,
    terminal_id: TerminalId,
}

/// What a resumable subscription streams.
#[derive(Clone, Debug)]
enum Source {
    ThreadLog {
        thread_id: ThreadId,
        /// How many of the last items a snapshot holds, or `None` for all of them.
        tail: Option<u32>,
    },
    EnvironmentIndex,
}

/// An open subscription to a stream that resumes from a cursor.
#[derive(Clone, Debug)]
struct ResumableSubscription {
    source: Source,
    /// The cursor of the last thing sent, a snapshot's end or an event, or `None` when the
    /// subscription needs a snapshot.
    sent: Option<Cursor>,
}

/// One connection's server session, which reaches Steady core through `steady`.
#[derive(Debug)]
pub struct ServerSession<S> {
    config: ServerConfig,
    steady: S,
    state: State,
    outputs: VecDeque<Output>,
    subscriptions: BTreeMap<SubscriptionId, Subscription>,
    /// How many Terminal attaches the client has asked for.
    attaches: u64,
}

impl<S> ServerSession<S>
where
    S: BuildMismatchPolicy
        + DedupeStore
        + RequestHandler
        + ThreadLogSource
        + EnvironmentIndexSource
        + TerminalSource,
{
    /// Starts a session for a new connection. The server speaks first, so its
    /// `server_hello` is already waiting in [`poll_output`](Self::poll_output).
    ///
    /// `nonce` must be fresh for every connection: Steady core draws it from a CSPRNG.
    pub fn new(config: ServerConfig, nonce: Nonce, steady: S) -> Self {
        let server_hello = ServerHello {
            protocol_major: PROTOCOL_MAJOR,
            build: config.build.clone(),
            environment_id: config.environment_id,
            capabilities: config.capabilities.clone(),
            nonce,
        };
        let mut session = Self {
            config,
            steady,
            state: State::AwaitingHello,
            outputs: VecDeque::new(),
            subscriptions: BTreeMap::new(),
            attaches: 0,
        };
        session.send(ControlFrame::ServerHello(server_hello));
        session
    }

    /// Handles one frame from the client, which arrived at `now`. Frames after the session
    /// has closed are ignored.
    pub fn handle_frame(&mut self, frame: Frame, now: Timestamp) {
        match (self.state, frame) {
            (State::Closed, _) => {}
            (State::AwaitingHello, Frame::Control(ControlFrame::Hello(hello))) => {
                self.handle_hello(hello);
            }
            (State::AwaitingHello, _) => {
                self.close_with_protocol_error("the client's first frame must be a hello");
            }
            (State::Open(principal), Frame::Control(ControlFrame::Request(request))) => {
                self.answer_request(principal, request, now);
            }
            (State::Open(_), Frame::Stream { stream_id, bytes }) => {
                // Without a Terminal under this id there is nothing to do: the client can send
                // input before it hears that its attach was refused.
                if let Some(terminal) = terminal(&self.subscriptions, stream_id) {
                    self.steady
                        .terminal_input(terminal.view, &terminal.terminal_id, bytes);
                }
            }
            (State::Open(_), _) => {
                self.close_with_protocol_error(
                    "after the handshake, the client may only send requests",
                );
            }
        }
    }

    /// Tells the session that the log of `thread_id` has changed: entries were appended, or
    /// its storage was replaced. Steady core calls it on every session after committing
    /// the change, and the session sends each subscriber to that log what it hasn't seen.
    /// A call with nothing new sends nothing.
    pub fn thread_log_changed(&mut self, thread_id: &ThreadId) {
        self.source_changed(
            |source| matches!(source, Source::ThreadLog { thread_id: it, .. } if it == thread_id),
        );
    }

    /// Tells the session that the Environment index has changed, as
    /// [`thread_log_changed`](Self::thread_log_changed) does for a Thread's log. Steady core
    /// calls it on every session after committing the change.
    pub fn environment_index_changed(&mut self) {
        self.source_changed(|source| matches!(source, Source::EnvironmentIndex));
    }

    /// Sends `view` the live output of its Terminal, which follows what the View was sent last.
    /// It does nothing once the View has detached.
    pub fn terminal_output(&mut self, view: TerminalViewId, bytes: &[u8]) {
        if self.is_attached(view) {
            self.send_stream(view.subscription_id, bytes, MAX_STREAM_BYTES);
        }
    }

    /// Starts `view` over from `snapshot`, because its Terminal's size changed. The output
    /// passed to [`terminal_output`](Self::terminal_output) from here on follows it. It does
    /// nothing once the View has detached.
    pub fn terminal_resync(&mut self, view: TerminalViewId, snapshot: &TerminalSnapshot) {
        if !self.is_attached(view) {
            return;
        }
        let subscription_id = view.subscription_id;
        self.send(ControlFrame::TerminalResync(TerminalResync {
            subscription_id,
            size: snapshot.size,
            snapshot_len: snapshot.bytes.len() as u64,
        }));
        self.send_stream(
            subscription_id,
            &snapshot.bytes,
            self.config.snapshot_chunk_bytes,
        );
    }

    /// The next thing Steady core must do, or `None` until the session is fed more input.
    pub fn poll_output(&mut self) -> Option<Output> {
        self.outputs.pop_front()
    }

    /// Whether the handshake has succeeded and the connection hasn't closed since.
    pub fn is_open(&self) -> bool {
        matches!(self.state, State::Open(_))
    }

    fn handle_hello(&mut self, hello: Hello) {
        if hello.protocol_major != PROTOCOL_MAJOR {
            return self.reject(RejectReason::MajorMismatch);
        }
        // While the major is 0, the builds must match exactly.
        if hello.build != self.config.build {
            if self.config.listener == Listener::Local
                && self.steady.local_build_mismatch(&hello.build) == BuildMismatchDecision::ReExec
            {
                return self.close();
            }
            return self.reject(RejectReason::BuildMismatch {
                server_build: self.config.build.clone(),
                upgrade: Upgrade::between(&hello.build, &self.config.build),
            });
        }
        match (hello.auth, self.config.listener) {
            (Auth::Local, Listener::Local) => {
                self.state = State::Open(Principal::Local);
                self.send(ControlFrame::Welcome {});
            }
            (Auth::Local, Listener::WebSocket) => self.reject(RejectReason::LocalAuthNotAllowed),
            (Auth::Unsupported, _) => self.reject(RejectReason::AuthFailed),
        }
    }

    fn answer_request(&mut self, principal: Principal, request: Request, now: Timestamp) {
        let Request {
            id,
            client_request_id,
            body,
        } = request;
        let outcome = match body {
            RequestBody::Ping => Outcome::Result(ResponseBody::Pong),
            RequestBody::Subscribe {
                subscription_id,
                stream,
            } => return self.subscribe(id, subscription_id, stream, now),
            RequestBody::Unsubscribe { subscription_id } => {
                match self.subscriptions.remove(&subscription_id) {
                    Some(subscription) => {
                        if let Subscription::Terminal(terminal) = subscription {
                            self.steady
                                .detach_terminal(terminal.view, &terminal.terminal_id);
                        }
                        Outcome::Result(ResponseBody::Unsubscribed)
                    }
                    None => request_error(
                        ErrorCode::UnknownSubscription,
                        "no subscription with this id is open",
                    ),
                }
            }
            RequestBody::ThreadLogPage {
                subscription_id,
                before,
                limit,
            } => self.thread_log_page(subscription_id, &before, limit),
            RequestBody::TerminalResize {
                subscription_id,
                size,
            } => match terminal(&self.subscriptions, subscription_id) {
                Some(terminal) => {
                    self.steady
                        .resize_terminal_view(terminal.view, &terminal.terminal_id, size);
                    Outcome::Result(ResponseBody::TerminalResized)
                }
                None => request_error(
                    ErrorCode::UnknownSubscription,
                    "no Terminal is attached under this id",
                ),
            },
            RequestBody::Unsupported => request_error(
                ErrorCode::UnknownRequest,
                "this build doesn't know the request type",
            ),
            body => self.dedupe_or_hand_over(principal, client_request_id, body, now),
        };
        self.respond(id, outcome);
    }

    /// Hands a request to Steady core, unless it mutates and must be refused or deduped.
    fn dedupe_or_hand_over(
        &mut self,
        principal: Principal,
        client_request_id: Option<UuidV7>,
        body: RequestBody,
        now: Timestamp,
    ) -> Outcome {
        if !body.mutates() {
            return self.steady.handle_request(principal, body, None, now);
        }
        let Some(client_request_id) = client_request_id else {
            return request_error(
                ErrorCode::MissingClientRequestId,
                "a mutating request must carry a client_request_id",
            );
        };
        let key = DedupeKey {
            principal,
            client_request_id,
        };
        match self.steady.recorded_response(&key) {
            Some(recorded) if within(DEDUPE_WINDOW, recorded.recorded_at, now) => recorded.outcome,
            _ => self.steady.handle_request(principal, body, Some(key), now),
        }
    }

    /// Answers a `subscribe` request, then starts delivering the stream.
    fn subscribe(
        &mut self,
        id: u64,
        subscription_id: SubscriptionId,
        stream: Stream,
        now: Timestamp,
    ) {
        if self.subscriptions.contains_key(&subscription_id) {
            return self.respond(
                id,
                request_error(
                    ErrorCode::SubscriptionIdInUse,
                    "a subscription with this id is already open",
                ),
            );
        }
        // Without a cursor it can resume from, the subscription starts with a snapshot.
        let subscription = match stream {
            Stream::ThreadLog {
                thread_id,
                cursor,
                tail,
            } => self
                .steady
                .thread_log_head(&thread_id)
                .map(|head| ResumableSubscription {
                    source: Source::ThreadLog { thread_id, tail },
                    sent: cursor
                        .filter(|cursor| can_resume(cursor, &head.cursor, head.retained_from_seq)),
                })
                .ok_or((ErrorCode::UnknownThread, "there is no such Thread")),
            Stream::EnvironmentIndex { cursor } => self
                .steady
                .environment_index_head()
                .map(|head| ResumableSubscription {
                    source: Source::EnvironmentIndex,
                    sent: cursor.filter(|cursor| {
                        can_resume(cursor, &head.cursor, head.retained_from_seq)
                            && self.missed_index_changes_are_recent(cursor, now)
                    }),
                })
                .ok_or((
                    ErrorCode::UnknownStream,
                    "this Steady keeps no Environment index",
                )),
            Stream::Terminal { terminal_id, size } => {
                return self.attach_terminal(id, subscription_id, terminal_id, size);
            }
            Stream::Unsupported => Err((
                ErrorCode::UnknownStream,
                "this build doesn't know the stream type",
            )),
        };
        match subscription {
            Ok(subscription) => {
                self.respond(id, Outcome::Result(ResponseBody::Subscribed));
                self.subscriptions
                    .insert(subscription_id, Subscription::Resumable(subscription));
                self.catch_up(subscription_id);
            }
            Err((code, message)) => self.respond(id, request_error(code, message)),
        }
    }

    /// Whether every change to the Environment index after `cursor` is within
    /// [`INDEX_RETENTION`]. The first one is the oldest.
    fn missed_index_changes_are_recent(&mut self, cursor: &Cursor, now: Timestamp) -> bool {
        self.steady
            .environment_index_changes_after(cursor, 1)
            .is_some_and(|missed| {
                missed
                    .iter()
                    .all(|change| within(INDEX_RETENTION, change.recorded_at, now))
            })
    }

    /// Catches up every subscription whose source `has_changed`.
    fn source_changed(&mut self, has_changed: impl Fn(&Source) -> bool) {
        let subscribers: Vec<SubscriptionId> = self
            .subscriptions
            .iter()
            .filter(|(_, subscription)| {
                matches!(subscription, Subscription::Resumable(it) if has_changed(&it.source))
            })
            .map(|(&subscription_id, _)| subscription_id)
            .collect();
        for subscription_id in subscribers {
            self.catch_up(subscription_id);
        }
    }

    /// Answers a `thread_log_page` request.
    ///
    /// The items are folded up to the last cursor the subscription was sent, not up to the
    /// head, so that the client, which applies frames in order, can put the page before the
    /// items it holds and carry on folding.
    fn thread_log_page(
        &mut self,
        subscription_id: SubscriptionId,
        before: &ItemId,
        limit: u32,
    ) -> Outcome {
        let Some(Subscription::Resumable(ResumableSubscription {
            source: Source::ThreadLog { thread_id, .. },
            sent,
        })) = self.subscriptions.get(&subscription_id)
        else {
            return request_error(
                ErrorCode::UnknownSubscription,
                "no Thread log is subscribed to under this id",
            );
        };
        let items = sent
            .and_then(|sent| self.steady.thread_log_items_at(thread_id, &sent))
            .unwrap_or_default();
        let Some(at) = items.as_slice().iter().position(|item| &item.id == before) else {
            return request_error(ErrorCode::UnknownItem, "the Thread log has no such item");
        };
        // From the newest back, so that a page the budget cuts short still joins on to `before`.
        let mut page: Vec<Item> = Vec::new();
        let mut page_bytes = 0;
        for item in items.as_slice()[..at].iter().rev().take(limit as usize) {
            let (item, item_bytes) = cut_item(item.clone(), MAX_SENT_LEN);
            page_bytes += item_bytes;
            if !page.is_empty() && page_bytes > self.config.snapshot_chunk_bytes {
                break;
            }
            page.push(item);
        }
        page.reverse();
        Outcome::Result(ResponseBody::ThreadLogPage {
            has_older: page.len() < at,
            items: page,
        })
    }

    /// Answers a `subscribe` request to a Terminal, then sends the snapshot.
    fn attach_terminal(
        &mut self,
        id: u64,
        subscription_id: SubscriptionId,
        terminal_id: TerminalId,
        size: TerminalSize,
    ) {
        let view = TerminalViewId {
            subscription_id,
            attach: self.attaches,
        };
        self.attaches += 1;
        let snapshot = match self.steady.attach_terminal(view, &terminal_id, size) {
            Ok(snapshot) => snapshot,
            Err(error) => return self.respond(id, Outcome::Error(error)),
        };
        self.subscriptions.insert(
            subscription_id,
            Subscription::Terminal(TerminalSubscription { view, terminal_id }),
        );
        self.respond(
            id,
            Outcome::Result(ResponseBody::TerminalAttached {
                size: snapshot.size,
                snapshot_len: snapshot.bytes.len() as u64,
            }),
        );
        self.send_stream(
            subscription_id,
            &snapshot.bytes,
            self.config.snapshot_chunk_bytes,
        );
    }

    fn is_attached(&self, view: TerminalViewId) -> bool {
        terminal(&self.subscriptions, view.subscription_id)
            .is_some_and(|terminal| terminal.view == view)
    }

    /// Sends a resumable subscription every event after the last cursor it was sent, starting
    /// with a snapshot when it has no cursor to resume from or that cursor can no longer resume.
    ///
    /// It sends at most one snapshot per call, so a cursor source whose snapshots and events
    /// disagree about the epoch can't keep it looping; the next call tries again.
    fn catch_up(&mut self, subscription_id: SubscriptionId) {
        let Some(Subscription::Resumable(subscription)) = self.subscriptions.get(&subscription_id)
        else {
            return;
        };
        let mut subscription = subscription.clone();
        let source = &subscription.source;
        let mut snapshot_sent = false;
        loop {
            let Some(sent) = subscription.sent else {
                if snapshot_sent {
                    break;
                }
                snapshot_sent = true;
                subscription.sent = self.send_snapshot(subscription_id, source);
                if subscription.sent.is_none() {
                    // Steady no longer has what it streams, so there is nothing to deliver.
                    self.subscriptions.remove(&subscription_id);
                    return;
                }
                continue;
            };
            match self.send_events_after(subscription_id, source, sent) {
                Some((last, count)) => {
                    subscription.sent = Some(last);
                    if count < EVENTS_PER_READ {
                        break;
                    }
                }
                // The storage was replaced or pruned, so the subscription starts over.
                None => subscription.sent = None,
            }
        }
        self.subscriptions
            .insert(subscription_id, Subscription::Resumable(subscription));
    }

    /// Sends up to [`EVENTS_PER_READ`] of the events after `sent`, and returns the cursor of
    /// the last one and how many there were. `None` when `sent` can't be resumed from.
    fn send_events_after(
        &mut self,
        subscription_id: SubscriptionId,
        source: &Source,
        sent: Cursor,
    ) -> Option<(Cursor, usize)> {
        let mut last = sent;
        let count = match source {
            Source::ThreadLog { thread_id, .. } => {
                let entries =
                    self.steady
                        .thread_log_entries_after(thread_id, &sent, EVENTS_PER_READ)?;
                let count = entries.len();
                for entry in entries {
                    last.seq = entry.seq;
                    self.send(ControlFrame::ThreadLogEntry(Box::new(ThreadLogEntry {
                        subscription_id,
                        cursor: last,
                        entry: cut_entry(entry),
                    })));
                }
                count
            }
            Source::EnvironmentIndex => {
                let changes = self
                    .steady
                    .environment_index_changes_after(&sent, EVENTS_PER_READ)?;
                let count = changes.len();
                for RecordedIndexChange { seq, change, .. } in changes {
                    last.seq = seq;
                    self.send(ControlFrame::EnvironmentIndexChange(
                        EnvironmentIndexChange {
                            subscription_id,
                            cursor: last,
                            change,
                        },
                    ));
                }
                count
            }
        };
        Some((last, count))
    }

    /// Sends a snapshot of `source` in chunks, then its end, and returns its cursor. `None`
    /// when Steady no longer has the source. For a tail window of a Thread's log, the snapshot
    /// holds only the last items.
    ///
    /// An item or record larger than the chunk budget goes in a chunk of its own. An item is cut
    /// short if it is too large even for that. A record never is, because its
    /// [`EnvironmentIndexSource`] keeps it small enough.
    fn send_snapshot(
        &mut self,
        subscription_id: SubscriptionId,
        source: &Source,
    ) -> Option<Cursor> {
        let budget = self.config.snapshot_chunk_bytes;
        match source {
            Source::ThreadLog { thread_id, tail } => {
                let ThreadLogSnapshot { cursor, items } =
                    self.steady.thread_log_snapshot(thread_id)?;
                let before_the_tail =
                    tail.map_or(0, |tail| items.len().saturating_sub(tail as usize));
                let items = items
                    .into_iter()
                    .skip(before_the_tail)
                    .map(|item| cut_item(item, MAX_SENT_LEN));
                for items in chunks(items, budget) {
                    self.send(ControlFrame::ThreadLogSnapshotChunk(
                        ThreadLogSnapshotChunk {
                            subscription_id,
                            items,
                        },
                    ));
                }
                self.send(ControlFrame::ThreadLogSnapshotEnd(ThreadLogSnapshotEnd {
                    subscription_id,
                    cursor,
                }));
                Some(cursor)
            }
            Source::EnvironmentIndex => {
                let EnvironmentIndexSnapshot { cursor, records } =
                    self.steady.environment_index_snapshot()?;
                let records = records.into_iter().map(|record| {
                    let len = json_len(&record);
                    (record, len)
                });
                for records in chunks(records, budget) {
                    self.send(ControlFrame::EnvironmentIndexSnapshotChunk(
                        EnvironmentIndexSnapshotChunk {
                            subscription_id,
                            records,
                        },
                    ));
                }
                self.send(ControlFrame::EnvironmentIndexSnapshotEnd(
                    EnvironmentIndexSnapshotEnd {
                        subscription_id,
                        cursor,
                    },
                ));
                Some(cursor)
            }
        }
    }

    fn respond(&mut self, id: u64, outcome: Outcome) {
        self.send(ControlFrame::Response(Response { id, outcome }));
    }

    fn send(&mut self, frame: ControlFrame) {
        self.outputs.push_back(Output::Send(Frame::Control(frame)));
    }

    /// Sends `bytes` in binary frames of at most `max` bytes each.
    fn send_stream(&mut self, stream_id: SubscriptionId, bytes: &[u8], max: usize) {
        self.outputs
            .extend(Frame::stream(stream_id, bytes, max).map(Output::Send));
    }

    fn reject(&mut self, reason: RejectReason) {
        self.send(ControlFrame::Rejected { reason });
        self.close();
    }

    fn close_with_protocol_error(&mut self, reason: &str) {
        self.send(ControlFrame::ProtocolError {
            reason: reason.to_owned(),
        });
        self.close();
    }

    fn close(&mut self) {
        self.state = State::Closed;
        self.subscriptions.clear();
        self.outputs.push_back(Output::Close);
    }
}

/// The Terminal attached under `subscription_id`, if one is.
fn terminal(
    subscriptions: &BTreeMap<SubscriptionId, Subscription>,
    subscription_id: SubscriptionId,
) -> Option<&TerminalSubscription> {
    match subscriptions.get(&subscription_id)? {
        Subscription::Terminal(terminal) => Some(terminal),
        Subscription::Resumable(_) => None,
    }
}

/// How many bytes `record` takes as JSON.
fn json_len(record: &IndexRecord) -> usize {
    serde_json::to_vec(record)
        .expect("a record always encodes")
        .len()
}

fn request_error(code: ErrorCode, message: &str) -> Outcome {
    Outcome::Error(RequestError {
        code,
        message: message.to_owned(),
    })
}

/// Whether a stream at `head`, which still has its events from `retained_from_seq` on, can
/// resume from `cursor`.
fn can_resume(cursor: &Cursor, head: &Cursor, retained_from_seq: u64) -> bool {
    cursor.epoch == head.epoch
        && cursor.seq <= head.seq
        && cursor.seq.saturating_add(1) >= retained_from_seq
}

/// Splits `values`, which each come with the bytes they take as JSON, into chunks of at most
/// `budget` bytes, or of one larger value.
fn chunks<T>(values: impl Iterator<Item = (T, usize)>, budget: usize) -> Vec<Vec<T>> {
    let mut chunks: Vec<Vec<T>> = Vec::new();
    let mut chunk_bytes = 0;
    for (value, value_bytes) in values {
        match chunks.last_mut() {
            Some(chunk) if chunk_bytes + value_bytes <= budget => chunk.push(value),
            _ => {
                chunks.push(vec![value]);
                chunk_bytes = 0;
            }
        }
        chunk_bytes += value_bytes;
    }
    chunks
}

/// Whether something recorded at `recorded_at` is less than `window` old at `now`. Something
/// recorded in the future, after the clock stepped back, is.
fn within(window: Duration, recorded_at: Timestamp, now: Timestamp) -> bool {
    let age = i128::from(now.unix_millis()) - i128::from(recorded_at.unix_millis());
    age < window.as_millis() as i128
}
