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
//!   - `devices` (by default none) are the paired Devices Steady knows, each with its
//!     `device_id`, its Ed25519 `public_key` (64 lowercase hex digits) and `revoked` (by default
//!     `false`);
//!   - `pairing_codes` (by default none) are the pairing codes Steady has minted, each with its
//!     `id`, its `code`, when it `expires_at`, its `wrong_attempts` so far (by default 0),
//!     whether it was `used` (by default `false`), and the Device it was `minted_by` (by default
//!     none, for a local client);
//!   - `next_device_ids` (by default none) are the ids of the next Devices that pair, in order;
//!   - `now` is the time the script starts at, by default `2026-01-01T00:00:00.000Z`;
//!   - `thread_logs` (by default none) are the Threads Steady has, each with its
//!     `thread_id`, its log's `epoch` (a ULID), its `entries` in seq order, and
//!     `retained_from_seq`, the oldest seq it can still resume from (by default 1: Thread
//!     logs are never pruned). Snapshots fold every entry, as a snapshot Steady kept would. A log may
//!     also set `snapshot_seq`: its snapshots then fold only the entries up to that seq, as
//!     a snapshot Steady cached earlier would, rather than every entry.
//!   - `environment_index` (by default none, so Steady refuses to stream it) is the
//!     Environment index: its `epoch` (a ULID), and the `changes` made to it so far, which are
//!     numbered from seq 1 and recorded at `now`. The protocol defines no record kinds, so
//!     scripts use made-up ones that start with `test_`.
//!   - `terminals` (by default none) are the Terminals Steady has, each with its
//!     `terminal_id`, its `size` (`columns` and `rows`), and the `screen` it starts with, as
//!     bytes. Its program echoes its input, as a shell's line editor does, and prints what
//!     `terminal_output` steps say. Its snapshot is `CSI 8 ; rows ; columns t`, which sets a
//!     terminal's size, then every byte it has shown, starting with `screen`: so it says at
//!     which size and which point in the output it was taken. Its size follows the View with
//!     the latest attach, resize or input.
//!   - `outcomes` (by default none) are what Steady's request handler answers the requests of
//!     Steady core's features with, in order: each a response's `result` or `error`.
//!   - `client` configures the client that the client run plays: the `protocol_major` it
//!     speaks (by default this build's), its `build` (by default the server's), its
//!     `capabilities` (by default none), its `client_kind` (by default `stead`) and its `auth`
//!     (by default `local`, or `device` with a `device_id` and raw 32-byte Ed25519 `private_key`
//!     seed as 64 lowercase hex digits, or `pair` with a `code`, a `device_name` and such a
//!     `private_key`). With a `pinned_environment_id`, such as a pairing link's, the client sends
//!     nothing to a server of another Environment.
//!   - `skip_client_run`, when set, says why the client run skips the script: its client
//!     side sends something a conforming client of this build never sends, such as a frame
//!     out of turn, or a request, stream or auth kind this build doesn't know. Only the
//!     server run plays it, so it doesn't count towards the script that every request and
//!     response needs the client runs to play.
//!
//!   `server` may also set `next_nonces` (fresh nonces for each connection after the first;
//!   when omitted or exhausted, later connections reuse `nonce`), `snapshot_chunk_bytes`, the
//!   session's snapshot chunk budget (1 puts each item in a chunk of its own), and
//!   `outbound_queue_bytes`, how many bytes of frames may wait for the client before a
//!   subscription falls behind. A frame counts for one byte more than its JSON, and a binary
//!   one for five more than its bytes, but each for at least 256.
//!
//!   Apart from the Thread logs and the Terminals, the in-memory storage starts empty. Its
//!   request handler answers `test_increment` by adding one to a counter, `device_revoke` and
//!   `pair_code_revoke` by revoking the Device (with the codes it minted) or the code, and any other
//!   request with the next of `outcomes`. It records the response to a mutating request for
//!   dedupe.
//! - `server`: the server sends `frame`, a JSON control frame.
//! - `client`: the client sends `frame`, a JSON control frame.
//! - `server_stream`: the server sends a binary stream frame, with this `stream_id` and
//!   `bytes`.
//! - `client_stream`: the client sends a binary stream frame, likewise.
//! - `server_closes`: the server closes the connection. If a `server` step follows, the client has
//!   reconnected, as after `drop_transport`.
//! - `client_stops_reading`: the client reads nothing until the next `server` or
//!   `server_stream` step, so the frames the server has for it wait in its queue. The client may
//!   still send frames meanwhile. Without this step, a script has the server send everything it
//!   has before the client sends a frame.
//! - `append`: Steady appends `entries` (in seq order) to the log of `thread_id`, then tells
//!   the session the log grew. With no entries, it only tells the session, as a spurious
//!   wake-up would.
//! - `replace_thread_log`: Steady's storage for the log of `thread_id` is replaced, as a
//!   database restore would, with a new `epoch` and `entries` (and no `snapshot_seq`); then
//!   Steady tells the session the log changed.
//! - `change_environment_index`: Steady makes `changes` to the Environment index, which take
//!   the next seqs and are recorded at the current time, then tells the session the index
//!   changed. With no changes, it only tells the session, as a spurious wake-up would.
//! - `prune_environment_index`: Steady drops its record of every change before the seq
//!   `retained_from_seq`. The index's records stay as they are.
//! - `replace_environment_index`: Steady's storage for the index is replaced, as a database
//!   restore would, with a new `epoch` and `changes`; then Steady tells the session the index
//!   changed.
//! - `terminal_output`: the program in the Terminal `terminal_id` prints `bytes`.
//! - `other_view_resizes`: a View on another connection makes the Terminal `terminal_id` this
//!   `size`, by having its latest input.
//! - `notification_clicked`: the user clicks a notification, and Steady passes the `click` to the
//!   session.
//! - `other_client_revokes_device`: a client on another connection revokes the Device `device_id`,
//!   and Steady tells the session.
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
//!     action has one, or to a tail window of its last `tail` items if it has that. It never
//!     has both.
//!   - `load_older`: the app loads up to `limit` items from before the oldest that the
//!     subscription `subscription_id` holds.
//!   - `subscribe_environment_index`: the app subscribes to the Environment index.
//!   - `unsubscribe`: the app ends the subscription `subscription_id`, which for a Terminal's
//!     detaches the View.
//!   - `attach_terminal`: the app attaches a View of this `size` to the Terminal
//!     `terminal_id`.
//!   - `terminal_input`: the app sends `bytes` to the Terminal attached as `subscription_id`.
//!   - `resize_terminal`: the app's View attached as `subscription_id` changes to `size`.
//!
//! Terminal bytes, in steps and in client state events, are lowercase hex, since they need
//! not be UTF-8.
//!
//! Run against the server session, `client` frames are inputs and `server` frames and
//! closes are the expected outputs, which must match exactly and in order. Run against the
//! client, it is the mirror image: `server` frames and closes are inputs, `client` frames
//! and client state events are the expected outputs, and actions drive the client API.
//! The server run skips `client_event` and `client_thread_log` steps and the actions that only
//! drive the client; the client run skips `append`, `replace_thread_log`, the three
//! `_environment_index` steps, `terminal_output`, `other_view_resizes`, `notification_clicked`
//! and `other_client_revokes_device`, which only drive Steady, `client_stops_reading`, since only the server can tell, and `advance_clock`, since the
//! client's clock only paces its reconnects.
#![allow(
    dead_code,
    reason = "the server run (stead-protocol) and the client run (stead-client) each read only their side's fields"
)]

use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use stead_protocol::environment_index::IndexChange;
use stead_protocol::handshake::{Build, Capabilities, ClientKind};
use stead_protocol::notification::NotificationClicked;
use stead_protocol::pairing::{DeviceName, PairingCode};
use stead_protocol::request::Outcome;
use stead_protocol::stream::{Cursor, Epoch, SubscriptionId};
use stead_protocol::terminal::{TerminalId, TerminalSize};
use stead_protocol::thread_log::{Entry, ThreadId};
use stead_protocol::{CloseReason, Ed25519PublicKey, Nonce, Timestamp, Ulid, UuidV7};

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
    #[serde(default)]
    pub devices: Vec<DeviceSetup>,
    #[serde(default)]
    pub pairing_codes: Vec<PairingCodeSetup>,
    #[serde(default)]
    pub next_device_ids: Vec<Ulid>,
    #[serde(default = "default_now")]
    pub now: Timestamp,
    #[serde(default)]
    pub thread_logs: Vec<ThreadLogSetup>,
    #[serde(default)]
    pub environment_index: Option<EnvironmentIndexSetup>,
    #[serde(default)]
    pub terminals: Vec<TerminalSetup>,
    #[serde(default)]
    pub outcomes: Vec<Outcome>,
    #[serde(default)]
    pub client: ClientSetup,
    #[serde(default)]
    pub skip_client_run: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceSetup {
    pub device_id: Ulid,
    pub public_key: Ed25519PublicKey,
    #[serde(default)]
    pub revoked: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairingCodeSetup {
    pub id: Ulid,
    pub code: PairingCode,
    pub expires_at: Timestamp,
    #[serde(default)]
    pub wrong_attempts: u32,
    #[serde(default)]
    pub used: bool,
    #[serde(default)]
    pub minted_by: Option<Ulid>,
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
    #[serde(default)]
    pub auth: ClientAuthSetup,
    #[serde(default)]
    pub pinned_environment_id: Option<Ulid>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ClientAuthSetup {
    #[default]
    Local,
    Device {
        device_id: Ulid,
        private_key: Hex,
    },
    Pair {
        code: PairingCode,
        device_name: DeviceName,
        private_key: Hex,
    },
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

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvironmentIndexSetup {
    pub epoch: Epoch,
    pub changes: Vec<IndexChange>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalSetup {
    pub terminal_id: TerminalId,
    pub size: TerminalSize,
    pub screen: Hex,
}

/// Bytes, which a script spells as lowercase hex.
#[derive(Clone, Debug, PartialEq)]
pub struct Hex(pub Vec<u8>);

impl<'de> Deserialize<'de> for Hex {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let digit = |byte: u8| match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        };
        let (pairs, rest) = text.as_bytes().as_chunks::<2>();
        let bytes: Option<Vec<u8>> = pairs
            .iter()
            .map(|&[high, low]| Some(digit(high)? << 4 | digit(low)?))
            .collect();
        bytes
            .filter(|_| rest.is_empty())
            .map(Self)
            .ok_or_else(|| D::Error::custom(format!("{text:?} isn't lowercase hex")))
    }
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
    #[serde(default)]
    pub next_nonces: Vec<Nonce>,
    pub listener: ListenerSetup,
    #[serde(default)]
    pub snapshot_chunk_bytes: Option<usize>,
    #[serde(default)]
    pub outbound_queue_bytes: Option<usize>,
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
    ServerStream {
        stream_id: u32,
        bytes: Hex,
    },
    ClientStream {
        stream_id: u32,
        bytes: Hex,
    },
    ServerCloses,
    ClientStopsReading,
    Append {
        thread_id: ThreadId,
        entries: Vec<Entry>,
    },
    ReplaceThreadLog {
        thread_id: ThreadId,
        epoch: Epoch,
        entries: Vec<Entry>,
    },
    ChangeEnvironmentIndex {
        changes: Vec<IndexChange>,
    },
    PruneEnvironmentIndex {
        retained_from_seq: u64,
    },
    ReplaceEnvironmentIndex {
        epoch: Epoch,
        changes: Vec<IndexChange>,
    },
    TerminalOutput {
        terminal_id: TerminalId,
        bytes: Hex,
    },
    OtherViewResizes {
        terminal_id: TerminalId,
        size: TerminalSize,
    },
    NotificationClicked {
        click: NotificationClicked,
    },
    OtherClientRevokesDevice {
        device_id: Ulid,
    },
    ServerCloseWithReason {
        reason: CloseReason,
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
        #[serde(default)]
        tail: Option<u32>,
    },
    LoadOlder {
        subscription_id: SubscriptionId,
        limit: u32,
    },
    SubscribeEnvironmentIndex,
    Unsubscribe {
        subscription_id: SubscriptionId,
    },
    AttachTerminal {
        terminal_id: TerminalId,
        size: TerminalSize,
    },
    TerminalInput {
        subscription_id: SubscriptionId,
        bytes: Hex,
    },
    ResizeTerminal {
        subscription_id: SubscriptionId,
        size: TerminalSize,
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
