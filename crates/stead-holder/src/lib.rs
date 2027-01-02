//! The holder process that keeps one Terminal or harness process alive across Steady restarts (ADR 0007).
//!
//! - [`paths`] resolves holder ids, Unix socket paths, and spool paths.
//! - [`spool`] is the durable, append-only record of what the holder's child did, in a
//!   format frozen from M1.
//! - [`protocol`] is holder protocol v1: the messages Steady and link shims exchange with a
//!   holder over its socket, and their framing. It is versioned apart from the spool.
//! - [`pipe`] runs the detached holder process. A pipe holder owns a headless child's stdio
//!   pipes. A PTY holder owns a Terminal's PTY, and feeds a `stead-vt` emulator.
//! - [`scope`] places a detached holder into a transient systemd user scope on Linux, with
//!   a `setsid` fallback elsewhere or when a user manager is unavailable.
//! - [`client`] is the public holder client for spawning, reconnecting to, reading from,
//!   acknowledging, writing input to, and signaling a holder, for attaching to and resizing a
//!   PTY holder's Terminal, and the link shims' client, whose frames the holder relays to
//!   Steady.
//!
//! Of the other workspace crates this one depends only on `stead-vt`, and in particular not on
//! `stead-harness`: the holder client takes its own spawn spec (spec #95). `cargo xtask
//! check-deps` enforces the edges.
#![deny(missing_docs)]

pub mod client;
pub mod paths;
pub mod pipe;
mod process;
pub mod protocol;
mod pty;
pub mod scope;
pub mod spool;
mod state;

#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod support;
