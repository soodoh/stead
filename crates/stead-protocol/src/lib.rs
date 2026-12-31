//! Stead's wire protocol, which owns the Thread log item schema (ADR 0011, ADR 0014).
//!
//! [`codec`] turns bytes into [`Frame`](codec::Frame)s and back, for both framings, so
//! every transport shares one codec. A control frame is a [`ControlFrame`], which is JSON
//! by the wire conventions:
//!
//! - Enums are internally tagged with a `type` field, and names are snake_case. The
//!   [`layout`] document has its own shape: `kind` tells its Tabs apart, and a node is told
//!   by which fields it has.
//! - Timestamps are [`Timestamp`]s: RFC 3339 UTC with milliseconds.
//! - Ids are strings: a [`Ulid`] for ids Steady assigns, and a [`UuidV7`] for client
//!   request ids. The exception is an id that only names something on one connection,
//!   such as a [`Request`](request::Request)'s `id`: the client picks it, and it is a
//!   number below 2^53.
//!
//! [`handshake`] holds the messages that open a connection, [`pairing`] holds what lets a new Device
//! open one, [`request`] holds the request
//! envelope the client uses once it is open, [`stream`] holds the subscriptions it streams
//! through, [`environment_index`] holds the Environment index's records, [`settings`] holds the
//! one about Steady's settings and what changes them, [`project`] holds a Project's metadata,
//! [`git_status`] holds a Project's or Thread directory's live git status,
//! [`forge`] holds the pull requests and issues a Thread is linked to,
//! [`harness`] holds the Harnesses that Steady knows and their profiles,
//! [`migration`] holds what a Migration found and did,
//! [`diagnostics`] holds what `doctor` reports and the holders that `holders_list` lists,
//! [`quota`] holds per-billing-account quota records,
//! [`usage_report`] holds the Cost & tokens usage report request and response,
//! [`notification`] holds the clicks on notifications,
//! [`notifier`] holds the local socket IPC protocol between Steady and macOS's `Stead Notifier.app`,
//! [`open_items`] holds a Project's open Threads, open Terminals, and per-Thread layouts,
//! [`thread`] holds a Thread's metadata, [`terminal`] holds what names and measures a Terminal,
//! and [`server`] holds the server session, the sans-IO state machine that Steady core runs for
//! each connection. [`client`] holds its counterpart, the client session core that `stead-client`
//! wraps. [`keepalive`] says how both ends notice a dead connection.
//!
//! [`layout`] holds the document that arranges a Thread's Terminals in Tabs and Panes, and the
//! operations that Steady and every client edit it with.
//!
//! The conformance fixtures in the repository's `fixtures/protocol/` are recorded
//! exchanges that the server session and the clients must reproduce exactly.
//!
//! With the `ts` feature, every wire type derives `ts_rs::TS`, so `cargo xtask gen-ts` can
//! generate the TypeScript client's types from it. With the `json-schema` feature, the layout
//! document's types derive `schemars::JsonSchema`.
#![deny(missing_docs)]

mod base64_bytes;
pub mod client;
pub mod codec;
mod control;
pub mod diagnostics;
pub mod environment_index;
pub mod forge;
pub mod git_status;
pub mod handshake;
pub mod harness;
pub mod keepalive;
pub mod layout;
pub mod migration;
pub mod notification;
pub mod notifier;
pub mod open_items;
pub mod pairing;
pub mod project;
pub mod quota;
pub mod request;
pub mod server;
pub mod settings;
pub mod stream;
mod string_id;
pub mod terminal;
pub mod thread;
pub mod thread_log;
pub mod usage_report;
mod wire;

pub use control::{CloseReason, ControlFrame};
pub use wire::{
    Ed25519PublicKey, Ed25519Signature, Nonce, ParseWireValueError, Timestamp, Ulid, UuidV7,
};
