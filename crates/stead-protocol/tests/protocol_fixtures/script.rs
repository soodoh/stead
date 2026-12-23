//! The `fixtures/protocol/<area>/<name>.jsonl` script format.
//!
//! A script is one recorded exchange between a client and Steady, as JSON lines. Each line
//! is one step, tagged by its `step` field, and the steps happen in file order:
//!
//! - `setup`, the first line and only there: how both sides are set up. `about` says what
//!   the script shows. `server` configures the server session: its `environment_id`,
//!   `build`, `capabilities`, `nonce`, and the `listener` the client came through
//!   (`local` for the Unix socket and the SSH bridge, `ws` for `/ws`). The remaining fields
//!   set up the in-memory hooks and storage traits, the clock, and the client:
//!   - `build_mismatch_policy` (`refuse` or `re_exec`, by default `refuse`) is what the
//!     build-mismatch hook answers;
//!   - `now` is the time the script starts at, by default `2026-01-01T00:00:00.000Z`;
//!   - `thread_logs` (by default none) are the Threads Steady has, each with its
//!     `thread_id`, its log's `epoch` (a ULID), its `entries` in seq order, and
//!     `retained_from_seq`, the oldest seq it can still resume from (by default 1: Thread
//!     logs are never pruned). Snapshots fold every entry, as a snapshot Steady kept would. A log may
//!     also set `snapshot_seq`: its snapshots then fold only the entries up to that seq, as
//!     a snapshot Steady cached earlier would, rather than every entry.
//!   - `outcomes` (by default none) are what Steady's request handler answers the requests of
//!     Steady core's features with, in order: each a response's `result` or `error`.
//!   - `client` configures the client that the client run plays: the `protocol_major` it
//!     speaks (by default this build's), its `build` (by default the server's), its
//!     `capabilities` (by default none) and its `client_kind` (by default `stead`). It always
//!     authenticates as `local`.
//!   - `skip_client_run`, when set, says why the client run skips the script: its client
//!     side sends something a conforming client of this build never sends, such as a frame
//!     out of turn, or a request, stream or auth kind this build doesn't know. Only the
//!     server run plays it.
//!
//!   `server` may also set `snapshot_chunk_bytes`, the session's snapshot chunk budget; 1
//!   puts each item in a chunk of its own.
//!
//!   Apart from the Thread logs, the in-memory storage starts empty. Its request handler
//!   answers `test_increment` by adding one to a counter, and any other request with the next
//!   of `outcomes`. It records the response to a mutating request for dedupe.
//! - `server`: the server sends `frame`, a JSON control frame.
//! - `client`: the client sends `frame`, a JSON control frame.
//! - `server_closes`: the server closes the connection.
//! - `append`: Steady appends `entries` (in seq order) to the log of `thread_id`, then tells
//!   the session the log grew. With no entries, it only tells the session, as a spurious
//!   wake-up would.
//! - `replace_thread_log`: Steady's storage for the log of `thread_id` is replaced, as a
//!   database restore would, with a new `epoch` and `entries` (and no `snapshot_seq`); then
//!   Steady tells the session the log changed.
//! - `client_event`: the client state `event` the client emits at this point.
//! - `client_thread_log`: the `items` that the client's subscription `subscription_id` holds at
//!   this point, folded from the snapshot and the entries it has received. An event for a live
//!   entry carries only the cursor, so this is what checks the client's fold.
//! - `action`: the client API `action` taken at this point, tagged by its `type`:
//!   - `drop_transport`: the transport dies, and frames still in flight are lost. The
//!     client reconnects, so the next connection begins, with the same setup and the same
//!     storage.
//!   - `advance_clock`: the clock moves on by `millis` milliseconds.
//!   - `request`: the app sends the request `body`, with `client_request_id` if the action
//!     has one.
//!   - `subscribe`: the app subscribes to the log of `thread_id`, from `cursor` if the
//!     action has one.
//!   - `unsubscribe`: the app ends the subscription `subscription_id`.
//!
//! Run against the server session, `client` frames are inputs and `server` frames and
//! closes are the expected outputs, which must match exactly and in order. Run against the
//! client, it is the mirror image: `server` frames and closes are inputs, `client` frames
//! and client state events are the expected outputs, and actions drive the client API.
//! The server run skips `client_event` and `client_thread_log` steps and the actions that only
//! drive the client;
//! the client run skips `append` and `replace_thread_log`, which only drive Steady, and
//! `advance_clock`, since the client's clock only paces its reconnects.
#![allow(
    dead_code,
    reason = "the server run (stead-protocol) and the client run (stead-client) each read only their side's fields"
)]

use serde::Deserialize;
use serde_json::Value;
use stead_protocol::handshake::{Build, Capabilities, ClientKind};
use stead_protocol::request::Outcome;
use stead_protocol::stream::{Cursor, Epoch, SubscriptionId};
use stead_protocol::thread_log::{Entry, ThreadId};
use stead_protocol::{Nonce, Timestamp, Ulid, UuidV7};

/// One parsed script.
#[derive(Debug)]
pub struct Script {
    pub setup: Setup,
    pub steps: Vec<Step>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Setup {
    pub about: String,
    pub server: ServerSetup,
    #[serde(default)]
    pub build_mismatch_policy: PolicyAnswer,
    #[serde(default = "default_now")]
    pub now: Timestamp,
    #[serde(default)]
    pub thread_logs: Vec<ThreadLogSetup>,
    #[serde(default)]
    pub outcomes: Vec<Outcome>,
    #[serde(default)]
    pub client: ClientSetup,
    #[serde(default)]
    pub skip_client_run: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientSetup {
    #[serde(default)]
    pub protocol_major: Option<u32>,
    #[serde(default)]
    pub build: Option<Build>,
    #[serde(default)]
    pub capabilities: Capabilities,
    #[serde(default)]
    pub client_kind: Option<ClientKind>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadLogSetup {
    pub thread_id: ThreadId,
    pub epoch: Epoch,
    #[serde(default = "first_seq")]
    pub retained_from_seq: u64,
    #[serde(default)]
    pub snapshot_seq: Option<u64>,
    pub entries: Vec<Entry>,
}

fn first_seq() -> u64 {
    1
}

fn default_now() -> Timestamp {
    "2026-01-01T00:00:00.000Z".parse().unwrap()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerSetup {
    pub environment_id: Ulid,
    pub build: Build,
    pub capabilities: Capabilities,
    pub nonce: Nonce,
    pub listener: ListenerSetup,
    #[serde(default)]
    pub snapshot_chunk_bytes: Option<usize>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListenerSetup {
    Local,
    Ws,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyAnswer {
    #[default]
    Refuse,
    ReExec,
}

/// One step after `setup`. Frames stay raw JSON, so that a server step checks the exact
/// wire shape and not just an equal value.
#[derive(Debug, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    Server {
        frame: Value,
    },
    Client {
        frame: Value,
    },
    ServerCloses,
    Append {
        thread_id: ThreadId,
        entries: Vec<Entry>,
    },
    ReplaceThreadLog {
        thread_id: ThreadId,
        epoch: Epoch,
        entries: Vec<Entry>,
    },
    ClientEvent {
        event: Value,
    },
    ClientThreadLog {
        subscription_id: SubscriptionId,
        items: Value,
    },
    Action {
        action: Action,
    },
}

/// What an `action` step does.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    DropTransport,
    AdvanceClock {
        millis: i64,
    },
    Request {
        body: Value,
        #[serde(default)]
        client_request_id: Option<UuidV7>,
    },
    Subscribe {
        thread_id: ThreadId,
        #[serde(default)]
        cursor: Option<Cursor>,
    },
    Unsubscribe {
        subscription_id: SubscriptionId,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
enum SetupLine {
    Setup(Setup),
}

/// Parses a script, or says which line is wrong.
pub fn parse(text: &str) -> Result<Script, String> {
    let mut lines = text
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty());
    let (_, first) = lines.next().ok_or("the script is empty")?;
    let SetupLine::Setup(setup) = serde_json::from_str(first)
        .map_err(|err| format!("line 1 must be the setup step: {err}"))?;
    let steps = lines
        .map(|(index, line)| {
            serde_json::from_str(line).map_err(|err| format!("line {}: {err}", index + 1))
        })
        .collect::<Result<_, _>>()?;
    Ok(Script { setup, steps })
}
