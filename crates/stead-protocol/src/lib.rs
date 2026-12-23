//! Stead's wire protocol, which owns the Thread log item schema (ADR 0011, ADR 0014).
//!
//! [`codec`] turns bytes into [`Frame`](codec::Frame)s and back, for both framings, so
//! every transport shares one codec. A control frame is a [`ControlFrame`], which is JSON
//! by the wire conventions:
//!
//! - Enums are internally tagged with a `type` field, and names are snake_case.
//! - Timestamps are [`Timestamp`]s: RFC 3339 UTC with milliseconds.
//! - Ids are strings: a [`Ulid`] for ids Steady assigns, and a [`UuidV7`] for client
//!   request ids. The exception is an id that only names something on one connection,
//!   such as a [`Request`](request::Request)'s `id`: the client picks it, and it is a
//!   number below 2^53.
//!
//! [`handshake`] holds the messages that open a connection, [`request`] holds the request
//! envelope the client uses once it is open, [`stream`] holds the subscriptions it streams
//! through, [`environment_index`] holds the Environment index's records, [`thread`] holds a
//! Thread's metadata, and [`server`] holds the server session, the sans-IO state machine that
//! Steady core runs for each connection. [`client`] holds its counterpart, the client session
//! core that `stead-client` wraps.
//!
//! The conformance fixtures in the repository's `fixtures/protocol/` are recorded
//! exchanges that the server session and the clients must reproduce exactly.
//!
//! With the `ts` feature, every wire type derives `ts_rs::TS`, so `cargo xtask gen-ts` can
//! generate the TypeScript client's types from it.
#![deny(missing_docs)]

pub mod client;
pub mod codec;
mod control;
pub mod environment_index;
pub mod handshake;
pub mod request;
pub mod server;
pub mod stream;
pub mod thread;
pub mod thread_log;
mod wire;

pub use control::ControlFrame;
pub use wire::{Nonce, ParseWireValueError, Timestamp, Ulid, UuidV7};
