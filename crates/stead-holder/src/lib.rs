//! The holder process that keeps one Terminal or harness process alive across Steady restarts (ADR 0007).
//!
//! - [`paths`] resolves holder ids, Unix socket paths, and spool paths.
//! - [`spool`] is the durable, append-only record of what the holder's child did, in a
//!   format frozen from M1.
//! - [`protocol`] is holder protocol v0: the messages Steady and link shims exchange with a
//!   holder over its socket, and their framing. It is versioned apart from the spool.
//! - [`pipe`] runs the detached pipe holder process that owns a headless child's stdio pipes.
//! - [`client`] is the public holder client for spawning, reconnecting to, reading from,
//!   acknowledging, writing input to, and signaling a pipe holder, and the link shims'
//!   client, whose frames the holder relays to Steady.
//!
//! This crate depends on no other workspace crate, and in particular not on `stead-harness`:
//! the holder client takes its own spawn spec (spec #95). `cargo xtask check-deps` enforces
//! the edges ADR 0014 sets out.
#![deny(missing_docs)]

pub mod client;
pub mod paths;
pub mod pipe;
pub mod protocol;
pub mod spool;
mod state;

#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod support;
